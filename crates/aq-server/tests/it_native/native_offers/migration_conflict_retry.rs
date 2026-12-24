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
/// The real full-index patch from a retained head that adds `head` to a main that adds
/// `main`, both from one base.
fn patch(head: &str, main: &str) -> Vec<u8> {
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
    git(p, &["diff", "--binary", "--full-index", &task, &main])
}

/// Replaces central Git's socket with one that answers `capabilities` and `diff.patch` (the
/// patch in `served`, or `object_unavailable` without one) and forwards everything else.
/// Records each `diff.patch` request.
fn serve_patches(c: &mut Case, served: Arc<Mutex<Option<Vec<u8>>>>) -> Arc<Mutex<Vec<Value>>> {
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
    let patch_requests = serve_patches(&mut c, served.clone());
    owner_actions(&mut c).await;
    Held {
        c,
        _git: git,
        predecessor,
        result,
        head: grant.base.clone(),
        served,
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

/// The conflict receipts, the kept result, pull request and return count, the integration
/// recovery task.delivery.show names, and the one attempt the next poll starts.
async fn assert_one_integration_attempt(mut h: Held, body: &Value) -> Held {
    assert_eq!(body["data"]["disposition"], "confirmed", "{body}");
    let types = receipts(body);
    assert!(types.contains(&"replacement_release".into()), "{body}");
    assert!(!types.contains(&"delivery_rerun".into()), "{body}");
    assert!(!types.contains(&"delivery_rerun_rehold".into()), "{body}");
    let one = |kind: &str| receipt(body, kind);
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
    assert_eq!(one("held_result"), [h.result.to_string()], "{body}");
    assert_eq!(one("retained_head"), [h.head.clone()], "{body}");
    assert_eq!(one("synced_main"), [MAIN.to_owned()], "{body}");
    // The retained head was compared with the latest synced main.
    let compared = h.patch_requests.lock().unwrap().clone();
    assert!(!compared.is_empty());
    assert_eq!(compared[0]["params"]["base"]["hex"], json!(h.head));
    assert_eq!(compared[0]["params"]["target"]["hex"], json!(MAIN));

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
    assert_eq!(
        recovery["source_conflict"]["kind"], "verified_by_retry",
        "{shown}"
    );
    let detail = recovery["source_conflict"]["detail"].as_str().unwrap();
    assert!(
        detail.contains(HEAD_MIGRATION) && detail.contains(MAIN_MIGRATION),
        "{shown}"
    );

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
    Box::pin(assert_one_integration_attempt(h, &body)).await;
}

/// Criterion 6: the same verified conflict for a result held on `publish_conflict` under a
/// supervisor queue hold; the queue hold stays.
#[tokio::test]
async fn a_migration_collision_held_on_publish_conflict_keeps_queue_holds() {
    let h = Box::pin(held("publish_conflict", true)).await;
    let (project, task) = (h.c.env.lineage.project_id, h.c.env.lineage.task_id);
    let hold = Uuid::new_v4();
    sqlx::query("INSERT INTO delivery_admission_holds(hold_id,project_id,task_id,mode,reason,release_condition,owner,activation,recorded_at_ms) VALUES($1,$2,$3,'queue','supervisor review','after review','{}','{}',1000)")
        .bind(hold).bind(project).bind(task).execute(&h.c.env.env.pool).await.unwrap();
    let body = retry(&h.c, Some("main a09fb704 took 0346"), true).await;
    let h = Box::pin(assert_one_integration_attempt(h, &body)).await;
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
    assert!(h.patch_requests.lock().unwrap().is_empty());
}

/// Criterion 3: central Git cannot compare the retained head with main.
#[tokio::test]
async fn an_asserted_conflict_central_git_cannot_compare_is_refused() {
    let h = Box::pin(held("returns_exhausted", true)).await;
    *h.served.lock().unwrap() = None;
    let body = retry(&h.c, None, true).await;
    assert_refused(&h, &body, "source_conflict_unverifiable").await;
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
