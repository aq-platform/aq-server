//! Task 50bf8165: a held result whose retained head adds a migration under a number the
//! latest synced main already took (aaa2b304 / PR #1089: `0355_delivery_hold_settlements.sql`
//! against main's `0355_dead_node_release_receipts.sql`). Only a source change on the same
//! task repairs it, so `task.retry` must release one integration replacement from the
//! retained head, whatever delivery held the result for (`returns_exhausted`,
//! `publish_conflict` with a supervisor queue hold), keep the result, its pull request, its
//! queue holds and the delivery return count, and name the conflict in its receipts. Without
//! a conflict a reasoned retry still reruns delivery; a conflict asserted with
//! `source_conflict` that cannot be shown is refused with a typed code, never re-held.
//!
//! Task a0e401db (27ccd63b, PR #784): the same retry for a result held on `publish_conflict`
//! whose conflict delivery recorded itself (`pull_request.await_checks` answered `conflict` on
//! the retained head), and for a retained head so far behind main that `diff.patch` refuses
//! with `limit_exceeded`: the migration directory listings of both commits are compared
//! instead. A refusal names the evidence that was missing.
//!
//! The real retry, poll and delivery-show routes run against central Git through a socket
//! that answers `diff.patch` with a real `git diff --binary --full-index` patch from the
//! retained head to main; the delivery facts of the held result are synthetic, as in
//! `conflict_retry`.
use super::conflict_retry::{attempts, delivery_show, offered, receipts, releases};
use super::holds::{holds_claim, owner_actions};
use crate::common::native_offer::{self, Case, poll_offered, setup};
use aq_delivery::git_grant::{GitGrant, fake::FakeGitHttp};
use aq_delivery::main_sync::{self, MainSync};
use aq_server::source_retention::Runtime;
use base64::Engine;
use http_body_util::BodyExt;
use serde_json::{Value, json};
use std::path::Path;
use std::sync::{Arc, Mutex};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixStream;
use tower::ServiceExt;
use uuid::Uuid;

const MIGRATIONS: &str = "crates/aq-server/migrations";
const HEAD_MIGRATION: &str = "0355_delivery_hold_settlements.sql";
const MAIN_MIGRATION: &str = "0355_dead_node_release_receipts.sql";
/// The latest synced main (a09fb704 in the live case).
const MAIN: &str = "a09fb704a09fb704a09fb704a09fb704a09fb704";

fn git(dir: &Path, args: &[&str]) -> Vec<u8> {
    let out = std::process::Command::new("git")
        .current_dir(dir)
        .args(args)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_AUTHOR_NAME", "aq")
        .env("GIT_AUTHOR_EMAIL", "aq@example.invalid")
        .env("GIT_COMMITTER_NAME", "aq")
        .env("GIT_COMMITTER_EMAIL", "aq@example.invalid")
        .output()
        .unwrap();
    assert!(out.status.success(), "{args:?}");
    out.stdout
}
/// A real repository: one base, a task commit that adds the migration `head` and a main
/// commit that adds `main`.
struct Fixture {
    dir: tempfile::TempDir,
    task: String,
    main: String,
}
fn fixture(head: &str, main: &str) -> Fixture {
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path();
    let write = |name: &str, text: &str| {
        std::fs::write(p.join(MIGRATIONS).join(name), text).unwrap();
    };
    let commit = || {
        git(p, &["add", "-A"]);
        git(p, &["commit", "-q", "--allow-empty", "-m", "fixture"]);
        String::from_utf8(git(p, &["rev-parse", "HEAD"]))
            .unwrap()
            .trim()
            .to_owned()
    };
    git(p, &["init", "-q", "--initial-branch=main"]);
    std::fs::create_dir_all(p.join(MIGRATIONS)).unwrap();
    write("0354_task_lease_handles.sql", "-- base\n");
    commit();
    git(p, &["checkout", "-q", "-b", "task"]);
    write(head, "-- retained head\n");
    let task = commit();
    git(p, &["checkout", "-q", "main"]);
    write(main, "-- main\n");
    let main = commit();
    Fixture { dir, task, main }
}
/// The real full-index patch from a retained head that adds `head` to a main that adds
/// `main`, both from one base.
fn patch(head: &str, main: &str) -> Vec<u8> {
    let f = fixture(head, main);
    git(
        f.dir.path(),
        &["diff", "--binary", "--full-index", &f.task, &f.main],
    )
}

/// aq-git's `tree` answer from the fixture (`git ls-tree`): the retained head reads as the
/// fixture's task commit and [`MAIN`] as its main commit. A listing longer than `limit` is
/// truncated.
fn tree(f: &Fixture, head: &str, params: &Value) -> Value {
    let oid = params["oid"]["hex"].as_str().unwrap();
    let oid = match oid {
        _ if oid == head => f.task.as_str(),
        MAIN => f.main.as_str(),
        other => other,
    };
    let listed = String::from_utf8(git(f.dir.path(), &["ls-tree", oid])).unwrap();
    let wanted = (params["entry"]["value"].as_str())
        .map(|name| String::from_utf8(hex::decode(name).unwrap()).unwrap());
    let mut entries: Vec<Value> = (listed.lines())
        .map(|line| {
            let (meta, name) = line.split_once('\t').unwrap();
            let mut meta = meta.split(' ');
            let (mode, kind, oid) = (meta.next(), meta.next(), meta.next());
            json!({"path":{"encoding":"utf8","value":name},"mode":mode,"type":kind,
                "oid":{"algorithm":"sha1","hex":oid}})
        })
        .filter(|e| {
            wanted
                .as_ref()
                .is_none_or(|w| e["path"]["value"] == w.as_str())
        })
        .collect();
    let limit = params["limit"].as_u64().unwrap() as usize;
    let truncated = entries.len() > limit;
    entries.truncate(limit);
    json!({"entries":entries,"truncated":truncated})
}

/// Replaces central Git's socket with one that answers `capabilities` and `diff.patch` (the
/// patch in `served`, or `object_unavailable` without one) and forwards everything else.
/// With a `listed` fixture, `diff.patch` refuses as `limit_exceeded` and `tree` answers from
/// that fixture for the retained `head`. Records each `diff.patch` request.
fn serve_patches(
    c: &mut Case,
    served: Arc<Mutex<Option<Vec<u8>>>>,
    listed: Arc<Mutex<Option<Fixture>>>,
    head: String,
) -> Arc<Mutex<Vec<Value>>> {
    let state = &mut c.env.env.state;
    let mut config = state.source_retention.as_ref().unwrap().config.clone();
    let upstream = config.git_socket.clone();
    config.git_socket = c.env.env._dir.path().join("migration-conflict.sock");
    let listener = tokio::net::UnixListener::bind(&config.git_socket).unwrap();
    state.source_retention = Some(Arc::new(Runtime::new(config).unwrap()));
    let seen = Arc::new(Mutex::new(Vec::new()));
    let requests = seen.clone();
    tokio::spawn(async move {
        loop {
            let (socket, _) = listener.accept().await.unwrap();
            let mut stream = BufReader::new(socket);
            let mut line = Vec::new();
            stream.read_until(b'\n', &mut line).await.unwrap();
            let request: Value = serde_json::from_slice(&line).unwrap();
            let mut reply =
                json!({"protocol_version":1, "request_id":request["request_id"], "ok":true});
            match request["operation"].as_str().unwrap() {
                "capabilities" => {
                    reply["result"] = json!({"operations":["diff.patch"],
                        "limits":{"diff_patch_bytes":aq_delivery::diff_patch::MAX_PATCH_BYTES}});
                }
                "diff.patch" if listed.lock().unwrap().is_some() => {
                    requests.lock().unwrap().push(request.clone());
                    reply = json!({"protocol_version":1, "request_id":request["request_id"],
                        "ok":false, "error":{"code":"limit_exceeded",
                        "message":"the patch exceeds the limit","retry":"never",
                        "details":{"limit":aq_delivery::diff_patch::MAX_PATCH_BYTES}}});
                }
                "tree" if listed.lock().unwrap().is_some() => {
                    let listed = listed.lock().unwrap();
                    reply["result"] = tree(listed.as_ref().unwrap(), &head, &request["params"]);
                }
                "diff.patch" => {
                    requests.lock().unwrap().push(request.clone());
                    let params = &request["params"];
                    match served.lock().unwrap().clone() {
                        Some(patch) => {
                            reply["result"] = json!({"format":aq_delivery::diff_patch::FORMAT,
                                "base":params["base"],"target":params["target"],"size":patch.len(),
                                "sha256":aq_admission::Digest::of(&patch),
                                "patch":{"encoding":"base64",
                                    "value":base64::engine::general_purpose::STANDARD.encode(&patch)}});
                        }
                        None => {
                            reply = json!({"protocol_version":1, "request_id":request["request_id"],
                                "ok":false, "error":{"code":"object_unavailable",
                                "message":"no such commit","details":{},"retry":"never"}});
                        }
                    }
                }
                _ => {
                    let mut up = BufReader::new(UnixStream::connect(&upstream).await.unwrap());
                    up.get_mut().write_all(&line).await.unwrap();
                    line.clear();
                    up.read_until(b'\n', &mut line).await.unwrap();
                    stream.get_mut().write_all(&line).await.unwrap();
                    continue;
                }
            }
            let mut bytes = serde_json::to_vec(&reply).unwrap();
            bytes.push(b'\n');
            stream.get_mut().write_all(&bytes).await.unwrap();
        }
    });
    seen
}

struct Held {
    c: Case,
    _git: FakeGitHttp,
    predecessor: Uuid,
    result: Uuid,
    head: String,
    served: Arc<Mutex<Option<Vec<u8>>>>,
    /// The fixture whose migration listings central Git serves after refusing the patch.
    listed: Arc<Mutex<Option<Fixture>>>,
    patch_requests: Arc<Mutex<Vec<Value>>>,
}

/// A successful result delivery held for `reason` at the return limit (3 returns), with an
/// open pull request, after its attempt stopped. Main was synced at [`MAIN`] when `synced`.
async fn held(reason: &str, synced: bool) -> Held {
    let mut c = setup().await;
    let repository = c.env.frozen.project.binding.repository_id;
    let git_root = (c.env.env.state.source_retention.as_ref())
        .unwrap()
        .config
        .git_root
        .clone();
    let git = FakeGitHttp::start(&git_root, repository, "refs/heads/main").await;
    let (previous, grant) = super::git_grant::granted_offer(&mut c, &git).await;
    let predecessor = previous.offered.lifecycle_binding.attempt_id;
    native_offer::fail(&c, predecessor).await;
    let result = seed(&c, predecessor, &grant, reason).await;
    if synced {
        let now = (c.env.env.state.clock)().timestamp_millis() as u64;
        let binding = &c.env.frozen.project.binding;
        main_sync::record(
            &c.env.env.pool,
            &MainSync {
                schema_version: 1,
                project_id: c.env.lineage.project_id,
                repository_id: repository,
                binding_generation: binding.repository_binding_generation,
                reference: "refs/heads/main".into(),
                head: MAIN.into(),
                retention_handle: Uuid::new_v4(),
                synced_at_ms: now - 1,
            },
            now - 1,
        )
        .await
        .unwrap();
    }
    let served = Arc::new(Mutex::new(Some(patch(HEAD_MIGRATION, MAIN_MIGRATION))));
    let listed = Arc::new(Mutex::new(None));
    let patch_requests = serve_patches(&mut c, served.clone(), listed.clone(), grant.base.clone());
    owner_actions(&mut c).await;
    Held {
        c,
        _git: git,
        predecessor,
        result,
        head: grant.base.clone(),
        served,
        listed,
        patch_requests,
    }
}

async fn seed(c: &Case, attempt: Uuid, grant: &GitGrant, reason: &str) -> Uuid {
    let lineage = &c.env.lineage;
    let report = Uuid::new_v4();
    let mut tx = c.env.env.pool.begin().await.unwrap();
    sqlx::query("SET LOCAL session_replication_role=replica")
        .execute(&mut *tx)
        .await
        .unwrap();
    let bytes = br#"{"outcome":"success"}"#.as_slice();
    sqlx::query("INSERT INTO profiled_result_reports(report_id,attempt_id,node_id,operation_id,report_bytes,report_digest,receipt_bytes,outcome_artifact_id) VALUES($1,$2,$3,$4,$5,encode(sha256($5),'hex'),'{}'::bytea,$4)")
        .bind(report).bind(attempt).bind(c.env.env.node).bind(Uuid::new_v4()).bind(bytes).execute(&mut *tx).await.unwrap();
    sqlx::query("INSERT INTO profiled_result_heads VALUES($1,$2)")
        .bind(attempt)
        .bind(report)
        .execute(&mut *tx)
        .await
        .unwrap();
    sqlx::query("INSERT INTO delivery_pushed_results(report_id,attempt_id,task_ref,head) VALUES($1,$2,$3,$4)")
        .bind(report).bind(attempt).bind(&grant.task_ref).bind(&grant.base).execute(&mut *tx).await.unwrap();
    sqlx::query("INSERT INTO delivery_decisions(result_id,task_id,decision,reason,decided_at_ms,facts_digest) VALUES($1,$2,'held',$3,1000,'held-under')")
        .bind(report).bind(lineage.task_id).bind(reason).execute(&mut *tx).await.unwrap();
    sqlx::query("INSERT INTO delivery_pull_requests(task_id,number,url,state,mergeable,checks_state,checks_failed,updated_at_ms) VALUES($1,1089,'https://example.test/pr/1089','open','mergeable','failed','[]',1000)")
        .bind(lineage.task_id).execute(&mut *tx).await.unwrap();
    sqlx::query("INSERT INTO delivery_tasks(task_id,returns) VALUES($1,3)")
        .bind(lineage.task_id)
        .execute(&mut *tx)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    report
}

/// `task.retry` with an owner `reason` and, when `asserted`, `source_conflict: true`.
async fn retry(c: &Case, reason: Option<&str>, asserted: bool) -> Value {
    let (task, project, operation) = (
        c.env.lineage.task_id,
        c.env.lineage.project_id,
        Uuid::new_v4(),
    );
    let mut action = json!({"operation_id":operation,"kind":"task.retry",
        "subject":{"type":"task","id":task,"revision":"1"},"expected_versions":{"task":"1"},
        "payload":{"operation_id":operation,"project_id":project,"expected_version":"1"}});
    if asserted {
        action["payload"]["source_conflict"] = true.into();
    }
    if let Some(reason) = reason {
        action["reason"] = reason.into();
    }
    let res = aq_server::build_admin_router(c.env.env.state.clone())
        .oneshot(
            axum::http::Request::post("/api/v1/actions")
                .header("x-aq-dev-email", "owner@localhost")
                .header("x-aq-request", "1")
                .header("content-type", "application/json")
                .body(axum::body::Body::from(action.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = res.status();
    let body: Value =
        serde_json::from_slice(&res.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert_eq!(status, 200, "{body}");
    body
}

/// The id of each receipt of `kind`.
fn receipt(body: &Value, kind: &str) -> Vec<String> {
    (body["data"]["receipt_refs"]
        .as_array()
        .into_iter()
        .flatten())
    .filter(|r| r["type"] == kind)
    .map(|r| r["id"].as_str().unwrap_or_default().to_owned())
    .collect()
}

async fn returns(c: &Case) -> i32 {
    sqlx::query_scalar("SELECT returns FROM delivery_tasks WHERE task_id=$1")
        .bind(c.env.lineage.task_id)
        .fetch_one(&c.env.env.pool)
        .await
        .unwrap()
}
async fn decision(h: &Held) -> (String, Option<String>) {
    sqlx::query_as("SELECT decision,facts_digest FROM delivery_decisions WHERE result_id=$1")
        .bind(h.result)
        .fetch_one(&h.c.env.env.pool)
        .await
        .unwrap()
}
async fn open_pull_requests(c: &Case) -> i64 {
    sqlx::query_scalar(
        "SELECT count(*) FROM delivery_pull_requests WHERE task_id=$1 AND state='open'",
    )
    .bind(c.env.lineage.task_id)
    .fetch_one(&c.env.env.pool)
    .await
    .unwrap()
}

/// What the retry verified.
enum Evidence {
    /// [`HEAD_MIGRATION`] on the retained head against [`MAIN_MIGRATION`] on [`MAIN`].
    Migration,
    /// The pull request conflict this delivery operation recorded on the retained head.
    Recorded(Uuid),
}

/// The conflict receipts, the kept result, pull request and return count, the integration
/// recovery task.delivery.show names, and the one attempt the next poll starts.
async fn assert_one_integration_attempt(mut h: Held, body: &Value, evidence: Evidence) -> Held {
    assert_eq!(body["data"]["disposition"], "confirmed", "{body}");
    let types = receipts(body);
    assert!(types.contains(&"replacement_release".into()), "{body}");
    assert!(!types.contains(&"delivery_rerun".into()), "{body}");
    assert!(!types.contains(&"delivery_rerun_rehold".into()), "{body}");
    let one = |kind: &str| receipt(body, kind);
    assert_eq!(one("held_result"), [h.result.to_string()], "{body}");
    assert_eq!(one("retained_head"), [h.head.clone()], "{body}");
    let recorded = match evidence {
        Evidence::Migration => {
            assert_eq!(
                one("source_conflict"),
                [format!("{MIGRATIONS}/{HEAD_MIGRATION}")],
                "{body}"
            );
            assert_eq!(
                one("source_conflict_main"),
                [format!("{MIGRATIONS}/{MAIN_MIGRATION}")],
                "{body}"
            );
            assert_eq!(one("synced_main"), [MAIN.to_owned()], "{body}");
            // The retained head was compared with the latest synced main.
            let compared = h.patch_requests.lock().unwrap().clone();
            assert!(!compared.is_empty());
            assert_eq!(compared[0]["params"]["base"]["hex"], json!(h.head));
            assert_eq!(compared[0]["params"]["target"]["hex"], json!(MAIN));
            false
        }
        Evidence::Recorded(operation) => {
            assert_eq!(one("source_conflict"), ["pull_request_conflict"], "{body}");
            assert_eq!(
                one("source_conflict_operation"),
                [operation.to_string()],
                "{body}"
            );
            assert!(one("source_conflict_main").is_empty(), "{body}");
            // Delivery's own record is the evidence: nothing was compared.
            assert!(h.patch_requests.lock().unwrap().is_empty());
            true
        }
    };

    assert!(!holds_claim(&h.c, h.predecessor).await, "{body}");
    assert_eq!(releases(&h.c).await, 1);
    assert_eq!(returns(&h.c).await, 3, "the return limit is not reset");
    assert_eq!(
        decision(&h).await,
        ("held".into(), Some("held-under".into())),
        "the held result stays recorded and is not rerun"
    );
    assert_eq!(
        open_pull_requests(&h.c).await,
        1,
        "the pull request is kept"
    );
    let hold_code: String = sqlx::query_scalar(
        "SELECT hold_code FROM task_limit_overrides WHERE task_id=$1 AND attempt_id=$2",
    )
    .bind(h.c.env.lineage.task_id)
    .bind(h.predecessor)
    .fetch_one(&h.c.env.env.pool)
    .await
    .unwrap();
    assert_eq!(hold_code, "source_conflict_integration");

    let shown = delivery_show(&h.c).await;
    let recovery = &shown["integration_recovery"];
    assert_eq!(recovery["result_id"], json!(h.result), "{shown}");
    let detail = recovery["source_conflict"]["detail"].as_str().unwrap();
    if recorded {
        assert_eq!(
            recovery["source_conflict"]["kind"], "pull_request_conflict",
            "{shown}"
        );
        assert!(detail.contains("pull request conflict"), "{shown}");
    } else {
        assert_eq!(
            recovery["source_conflict"]["kind"], "verified_by_retry",
            "{shown}"
        );
        assert!(
            detail.contains(HEAD_MIGRATION) && detail.contains(MAIN_MIGRATION),
            "{shown}"
        );
    }

    // A second retry before the poll starts nothing more.
    let again = retry(&h.c, Some("again"), false).await;
    assert!(
        !receipts(&again).contains(&"replacement_release".into()),
        "{again}"
    );
    assert!(
        !receipts(&again).contains(&"delivery_rerun".into()),
        "{again}"
    );
    assert_eq!(releases(&h.c).await, 1);

    let before = attempts(&h.c).await;
    h.c.request.operation_id = Uuid::new_v4();
    let (status, polled) = poll_offered(&h.c).await;
    assert_eq!(status, 200, "{polled}");
    assert_eq!(offered(&polled), 1, "{polled}");
    assert_eq!(
        attempts(&h.c).await,
        before + 1,
        "exactly one integration attempt"
    );
    assert_eq!(returns(&h.c).await, 3);
    h
}

/// Criterion 1: held at the return limit, the owner's reasoned retry releases one integration
/// replacement from the retained head instead of `delivery_rerun` + `delivery_rerun_rehold`.
#[tokio::test]
async fn a_migration_collision_held_at_the_return_limit_gets_one_integration_attempt() {
    let h = Box::pin(held("returns_exhausted", true)).await;
    assert!(holds_claim(&h.c, h.predecessor).await);
    let body = retry(
        &h.c,
        Some("PR head adds migrations/0355_delivery_hold_settlements.sql; main already has 0355"),
        false,
    )
    .await;
    Box::pin(assert_one_integration_attempt(
        h,
        &body,
        Evidence::Migration,
    ))
    .await;
}

/// A supervisor queue hold on the task.
async fn queue_hold(h: &Held) -> Uuid {
    let (project, task) = (h.c.env.lineage.project_id, h.c.env.lineage.task_id);
    let hold = Uuid::new_v4();
    sqlx::query("INSERT INTO delivery_admission_holds(hold_id,project_id,task_id,mode,reason,release_condition,owner,activation,recorded_at_ms) VALUES($1,$2,$3,'queue','supervisor review','after review','{}','{}',1000)")
        .bind(hold).bind(project).bind(task).execute(&h.c.env.env.pool).await.unwrap();
    hold
}
async fn assert_queue_hold_kept(h: &Held, hold: Uuid) {
    let kept: (i64, i64, i64) = sqlx::query_as(
        "SELECT (SELECT count(*) FROM delivery_admission_holds WHERE hold_id=$1),
                (SELECT count(*) FROM delivery_admission_releases WHERE hold_id=$1),
                (SELECT count(*) FROM delivery_admission_withdrawals WHERE hold_id=$1)",
    )
    .bind(hold)
    .fetch_one(&h.c.env.env.pool)
    .await
    .unwrap();
    assert_eq!(kept, (1, 0, 0), "the supervisor queue hold is kept");
}

/// Criterion 6: the same verified conflict for a result held on `publish_conflict` under a
/// supervisor queue hold; the queue hold stays.
#[tokio::test]
async fn a_migration_collision_held_on_publish_conflict_keeps_queue_holds() {
    let h = Box::pin(held("publish_conflict", true)).await;
    let hold = queue_hold(&h).await;
    let body = retry(&h.c, Some("main a09fb704 took 0346"), true).await;
    let h = Box::pin(assert_one_integration_attempt(
        h,
        &body,
        Evidence::Migration,
    ))
    .await;
    assert_queue_hold_kept(&h, hold).await;
}

/// `pull_request.await_checks` answered `conflict` for the held result's exact retained head.
async fn record_pull_request_conflict(h: &Held) -> Uuid {
    let lineage = &h.c.env.lineage;
    let (namespace, operation) = (Uuid::new_v4(), Uuid::new_v4());
    let pool = &h.c.env.env.pool;
    sqlx::query("INSERT INTO playbook_namespaces(namespace_id,generation,name,workspace_id,project_id,owner_user_id,catalog_digest,source_digest) VALUES($1,1,'conflict',$2,$3,$4,repeat('a',64),repeat('b',64))")
        .bind(namespace).bind(lineage.workspace_id).bind(lineage.project_id).bind(h.c.env.actor).execute(pool).await.unwrap();
    sqlx::query("INSERT INTO playbook_host_operations(operation_id,namespace_id,generation,intent_id,command_name,subject_id,subject_revision,request,status,output,created_at_ms,completed_at_ms) VALUES($1,$2,1,$3,'pull_request.await_checks',$4,0,$5,'conflict','{}',900,900)")
        .bind(operation).bind(namespace).bind(operation.to_string()).bind(lineage.task_id.to_string())
        .bind(json!({"result_ready":{"result_id":h.result,"attempt_id":h.predecessor},"result_head":h.head,"pull_request":1089}))
        .execute(pool).await.unwrap();
    operation
}

/// Task a0e401db criterion 2: a result held on `publish_conflict` whose pull request conflict
/// delivery recorded on the retained head. `source_conflict=true` releases one integration
/// replacement on that record alone (no main was synced here), keeping the pull request, the
/// queue hold and the return count, with source conflict receipts naming the record.
#[tokio::test]
async fn a_recorded_conflict_held_on_publish_conflict_gets_one_integration_attempt() {
    let h = Box::pin(held("publish_conflict", false)).await;
    let operation = record_pull_request_conflict(&h).await;
    let hold = queue_hold(&h).await;
    let body = retry(&h.c, None, true).await;
    let evidence = Evidence::Recorded(operation);
    let h = Box::pin(assert_one_integration_attempt(h, &body, evidence)).await;
    assert_queue_hold_kept(&h, hold).await;
}

/// Task a0e401db criterion 2 (PR #784's 0298): a retained head so far behind main that
/// central Git refuses the patch as `limit_exceeded`. The migration listings of both commits
/// show the taken number, and the retry releases one integration replacement.
#[tokio::test]
async fn a_migration_collision_behind_a_patch_too_large_is_read_from_the_listings() {
    let h = Box::pin(held("publish_conflict", true)).await;
    *h.listed.lock().unwrap() = Some(fixture(HEAD_MIGRATION, MAIN_MIGRATION));
    *h.served.lock().unwrap() = None;
    let hold = queue_hold(&h).await;
    let body = retry(&h.c, None, true).await;
    let h = Box::pin(assert_one_integration_attempt(
        h,
        &body,
        Evidence::Migration,
    ))
    .await;
    assert_queue_hold_kept(&h, hold).await;
}

/// The listings of a too-large patch show no taken number: the asserted conflict is refused
/// as not found, never re-held.
#[tokio::test]
async fn listings_without_a_collision_disprove_the_asserted_conflict() {
    let h = Box::pin(held("publish_conflict", true)).await;
    *h.listed.lock().unwrap() = Some(fixture(
        "0356_delivery_hold_settlements.sql",
        MAIN_MIGRATION,
    ));
    let body = retry(&h.c, None, true).await;
    assert_refused(&h, &body, "source_conflict_not_found").await;
}

/// Criterion 2: with no source conflict on main (an environmental CI failure), the reasoned
/// retry still reruns delivery and starts no agent.
#[tokio::test]
async fn without_a_collision_a_reasoned_retry_still_reruns_delivery() {
    let h = Box::pin(held("returns_exhausted", true)).await;
    *h.served.lock().unwrap() = Some(patch("0356_delivery_hold_settlements.sql", MAIN_MIGRATION));
    let body = retry(&h.c, Some("CI runner lost its database"), false).await;
    assert_eq!(body["data"]["disposition"], "confirmed", "{body}");
    let types = receipts(&body);
    assert!(types.contains(&"delivery_rerun".into()), "{body}");
    assert!(!types.contains(&"replacement_release".into()), "{body}");
    assert!(!types.contains(&"source_conflict".into()), "{body}");
    assert!(holds_claim(&h.c, h.predecessor).await);
    assert_eq!(releases(&h.c).await, 0);
}

/// Criterion 3: a conflict asserted with `source_conflict` that cannot be verified is refused
/// with a typed code; delivery is not rerun and nothing is released. Here no main was synced.
#[tokio::test]
async fn an_asserted_conflict_without_a_synced_main_is_refused() {
    let h = Box::pin(held("returns_exhausted", false)).await;
    let body = retry(&h.c, Some("migration conflict"), true).await;
    assert_refused(&h, &body, "source_conflict_unverifiable").await;
    assert_missing(&body, &["no_recorded_conflict", "main_not_synced"]);
    assert!(h.patch_requests.lock().unwrap().is_empty());
}

/// Criterion 3: central Git cannot compare the retained head with main.
#[tokio::test]
async fn an_asserted_conflict_central_git_cannot_compare_is_refused() {
    let h = Box::pin(held("returns_exhausted", true)).await;
    *h.served.lock().unwrap() = None;
    let body = retry(&h.c, None, true).await;
    assert_refused(&h, &body, "source_conflict_unverifiable").await;
    assert_missing(
        &body,
        &["no_recorded_conflict", "migration_catalog_unreadable"],
    );
}

/// Task a0e401db criterion 3: the patch is too large and central Git truncates the listing.
#[tokio::test]
async fn an_asserted_conflict_whose_listing_is_truncated_is_refused() {
    let h = Box::pin(held("publish_conflict", true)).await;
    let f = fixture(HEAD_MIGRATION, MAIN_MIGRATION);
    for n in 0..1000 {
        std::fs::write(f.dir.path().join(MIGRATIONS).join(format!("x{n}.md")), "").unwrap();
    }
    git(f.dir.path(), &["add", "-A"]);
    git(f.dir.path(), &["commit", "-q", "--amend", "--no-edit"]);
    let main = String::from_utf8(git(f.dir.path(), &["rev-parse", "HEAD"])).unwrap();
    *h.listed.lock().unwrap() = Some(Fixture {
        main: main.trim().to_owned(),
        ..f
    });
    let body = retry(&h.c, None, true).await;
    assert_refused(&h, &body, "source_conflict_unverifiable").await;
    assert_missing(
        &body,
        &["no_recorded_conflict", "migration_catalog_unreadable"],
    );
}

/// The refusal names each piece of missing evidence, in order.
fn assert_missing(body: &Value, missing: &[&str]) {
    let named: Vec<&str> = (body["data"]["blocking_refs"]
        .as_array()
        .into_iter()
        .flatten())
    .filter(|r| r["type"] == "source_conflict_missing_evidence")
    .map(|r| r["id"].as_str().unwrap())
    .collect();
    assert_eq!(named, missing, "{body}");
}

/// Criterion 3: the latest synced main shows no conflict with the retained head.
#[tokio::test]
async fn an_asserted_conflict_main_disproves_is_refused() {
    let h = Box::pin(held("returns_exhausted", true)).await;
    *h.served.lock().unwrap() = Some(patch("0356_delivery_hold_settlements.sql", MAIN_MIGRATION));
    let body = retry(&h.c, None, true).await;
    assert_refused(&h, &body, "source_conflict_not_found").await;
}

async fn assert_refused(h: &Held, body: &Value, code: &str) {
    assert_eq!(body["data"]["disposition"], "rejected", "{body}");
    assert_eq!(body["data"]["reason"], code, "{body}");
    assert!(!receipts(body).contains(&"delivery_rerun".into()), "{body}");
    assert_eq!(
        decision(h).await,
        ("held".into(), Some("held-under".into())),
        "no rerun"
    );
    assert_eq!(returns(&h.c).await, 3);
    assert!(holds_claim(&h.c, h.predecessor).await);
    assert_eq!(releases(&h.c).await, 0);
}

/// The retained head task.retry compares (`18f8fa48` on the aq-git task branch in 27ccd63b).
const RETAINED_HEAD: &str = "18f8fa484f6d4a9509648918f8c05c064b883a9f";
/// The pull request head the forge shows (`727a9dc7`), another commit than the retained head.
const FORGE_HEAD: &str = "727a9dc7727a9dc7727a9dc7727a9dc7727a9dc7";
/// The head the remote's main moved to, which the project policy's own handle never held.
const REMOTE_MAIN: &str = "d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0";

/// The held result of 27ccd63b as production recorded it: the retained head on the aq-git task
/// branch is not the base its attempt started from, the forge pull request is at a third
/// commit, and the attempt's source custody is that task branch (an `aq.git-task-ref` receipt).
async fn retained_on_the_task_branch(h: &Held) {
    let pool = &h.c.env.env.pool;
    sqlx::query("UPDATE delivery_pushed_results SET head=$2 WHERE report_id=$1")
        .bind(h.result)
        .bind(RETAINED_HEAD)
        .execute(pool)
        .await
        .unwrap();
    sqlx::query("UPDATE delivery_pull_requests SET checks_head=$2 WHERE task_id=$1")
        .bind(h.c.env.lineage.task_id)
        .bind(FORGE_HEAD)
        .execute(pool)
        .await
        .unwrap();
    let id = format!("aq.git-task-ref/{}", h.result);
    let fact = json!({"ref": aq_delivery::commands::task_branch(h.c.env.lineage.task_id),
        "head": RETAINED_HEAD});
    let receipt = crate::common::profiled::artifact(&id, &serde_json::to_vec(&fact).unwrap());
    // As `native_offer::fail` sets the synthetic stop and retention of the stopped attempt.
    let mut tx = pool.begin().await.unwrap();
    sqlx::query("SET LOCAL session_replication_role=replica")
        .execute(&mut *tx)
        .await
        .unwrap();
    sqlx::query(
        "UPDATE profiled_authority_hot SET state=jsonb_set(state,'{retention,receipt}',$2)
         WHERE attempt_id=$1",
    )
    .bind(h.predecessor)
    .bind(json!(receipt))
    .execute(&mut *tx)
    .await
    .unwrap();
    tx.commit().await.unwrap();
}

/// A `project.binding.refs.add` after the predecessor started: the project binding and central
/// aq-git move to repository binding generation 2, a generation that only changed allowed refs,
/// and the latest synced main is recorded under it. The remote's main has moved past what the
/// project policy's static retention handle holds.
async fn approve_a_source_ref(h: &mut Held) {
    // The project follows its main branch, as 27ccd63b's does.
    let state = &mut h.c.env.env.state;
    let mut config = (*state.config).clone();
    let profiled = Arc::make_mut(config.profiled_execution.as_mut().unwrap());
    profiled.revision += 1;
    profiled.projects[0].source = aq_admission::SourceSelection::NamedRef {
        reference: aq_admission::Label::new("refs/heads/main").unwrap(),
    };
    state.config = Arc::new(config);
    aq_server::profiled_execution::policies::install(state)
        .await
        .unwrap();
    let (pool, c) = (&h.c.env.env.pool, &h.c);
    let (project, repository) = (
        c.env.lineage.project_id,
        c.env.frozen.project.binding.repository_id,
    );
    sqlx::query(
        "UPDATE project_execution_bindings SET revision=revision+1,
           binding=jsonb_set(binding,'{repository_binding_generation}','2') WHERE project_id=$1",
    )
    .bind(project)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query("INSERT INTO repository_binding_ref_changes(repository_id,generation,project_id,operation_id,recorded_at_ms) VALUES($1,2,$2,$3,1)")
        .bind(repository).bind(project).bind(Uuid::new_v4()).execute(pool).await.unwrap();
    let loss = &c.source_loss;
    loss.binding_generation
        .store(2, std::sync::atomic::Ordering::SeqCst);
    *loss.remote_main.lock().unwrap() = Some(REMOTE_MAIN.into());
    let now = (c.env.env.state.clock)().timestamp_millis() as u64;
    main_sync::record(
        pool,
        &MainSync {
            schema_version: 1,
            project_id: project,
            repository_id: repository,
            binding_generation: 2,
            reference: "refs/heads/main".into(),
            head: "a".repeat(40),
            retention_handle: Uuid::new_v4(),
            synced_at_ms: now - 1,
        },
        now - 1,
    )
    .await
    .unwrap();
}

/// Task b56041f3 (27ccd63b, PR #784): `task.retry source_conflict=true` released one
/// integration replacement of a held, published result whose custody is its aq-git task branch
/// and whose forge pull request head differs from the retained head. The predecessor's retained
/// export was taken under repository binding generation 1; the project is now at 2. The
/// replacement used to observe the configured ref unenrolled: the remote's current main against
/// the project policy's static retention handle, refused as `source_retained_object_mismatch`
/// at "initial source read" on every poll. It now observes the followed ref's retained main
/// sync, as a first offer does, passes the initial source read and starts, and its grant leases
/// the task branch it resumes from.
#[tokio::test]
async fn an_integration_replacement_across_a_binding_generation_passes_the_initial_source_read() {
    let mut h = Box::pin(held("publish_conflict", true)).await;
    retained_on_the_task_branch(&h).await;
    approve_a_source_ref(&mut h).await;
    let body = retry(&h.c, None, true).await;
    assert_eq!(body["data"]["disposition"], "confirmed", "{body}");
    assert!(
        receipts(&body).contains(&"replacement_release".into()),
        "{body}"
    );
    assert_eq!(
        receipt(&body, "retained_head"),
        [RETAINED_HEAD.to_owned()],
        "{body}"
    );
    assert_eq!(releases(&h.c).await, 1);

    let before = attempts(&h.c).await;
    // Bounded: before the fix every poll was refused, so an unbounded wait never ends.
    let mut polled = Value::Null;
    for _ in 0..20 {
        h.c.request.operation_id = Uuid::new_v4();
        let (status, body) = native_offer::poll(&h.c).await;
        assert!(status == 200 || status == 503, "{body}");
        let refusal: Option<Value> =
            sqlx::query_scalar("SELECT refusal FROM task_offer_refusals WHERE task_id=$1")
                .bind(h.c.env.lineage.task_id)
                .fetch_optional(&h.c.env.env.pool)
                .await
                .unwrap();
        assert_eq!(refusal, None, "no source observation refusal: {body}");
        if body["body"]["offers"]
            .as_array()
            .is_some_and(|o| !o.is_empty())
        {
            polled = body;
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    assert_eq!(offered(&polled), 1, "{polled}");
    assert_eq!(
        attempts(&h.c).await,
        before + 1,
        "exactly one integration attempt"
    );

    // The attempt's source is the followed ref's retained main under generation 2, never the
    // remote head the policy's handle does not hold.
    let next: (Uuid, Vec<u8>) = sqlx::query_as(
        "SELECT a.attempt_id,e.request_bytes FROM execution_attempts a
         JOIN profiled_launch_source_exports x USING(attempt_id)
         JOIN profiled_source_exports e USING(operation_id)
         WHERE a.task_id=$1 AND a.attempt_id<>$2",
    )
    .bind(h.c.env.lineage.task_id)
    .bind(h.predecessor)
    .fetch_one(&h.c.env.env.pool)
    .await
    .unwrap();
    let export: aq_profiled_state::source_export::Request =
        serde_json::from_slice(&next.1).unwrap();
    assert_eq!(export.binding_generation, 2);
    assert_eq!(export.base.hex, "a".repeat(40));
    assert_ne!(export.base.hex, REMOTE_MAIN);
    let task_ref: String =
        sqlx::query_scalar("SELECT task_ref FROM delivery_git_grants WHERE attempt_id=$1")
            .bind(next.0)
            .fetch_one(&h.c.env.env.pool)
            .await
            .unwrap();
    assert_eq!(
        task_ref,
        aq_delivery::commands::task_branch(h.c.env.lineage.task_id),
        "it resumes from the retained task branch"
    );
}
