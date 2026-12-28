//! Git submodules M9 over disposable PostgreSQL state, a recorded aq-git
//! peer and a real disposable child Git repository: a parent task blocked by
//! a writable child task updates its pin only from the child's verified
//! protected delivery. The parent P pins child A at `deps/shared`; child main
//! has advanced to B; the child task's tip T was squash-delivered as C (not
//! T), and main moved on to E. Only A -> C is ever authorized or mounted.
//! The trusted worker's index update itself is covered in aq-node-git.
use super::source_inventories::{auth, get, grant, setup_from};
use super::submodule_mappings::{
    Child, blob, configure_delivery, install_parent, map_all, owner, poll, refusal, register_child,
};
use crate::common::native_offer::{self, Case};
use axum::http::StatusCode;
use serde_json::{Value, json};
use std::{path::Path, process::Command};
use uuid::Uuid;

const PATH: &str = "deps/shared";

/// The parent's main head.
fn parent_head() -> String {
    "a".repeat(40)
}

struct Commits {
    /// The original pin the parent records.
    a: String,
    /// Child main before the parent is prepared.
    b: String,
    /// The child task's own tip (never delivered as itself).
    t: String,
    /// The protected squash of T onto B.
    c: String,
    /// A later child main.
    e: String,
}

fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(["-c", "user.name=AQ test", "-c", "user.email=aq@aq.invalid"])
        .args([
            "-c",
            "commit.gpgsign=false",
            "-c",
            "core.hooksPath=/dev/null",
        ])
        .args(args)
        .output()
        .unwrap();
    assert!(out.status.success(), "git {args:?}: {out:?}");
    String::from_utf8(out.stdout).unwrap().trim().to_owned()
}

fn commit(dir: &Path, bytes: &str, message: &str) -> String {
    std::fs::write(dir.join("shared.txt"), bytes).unwrap();
    git(dir, &["add", "shared.txt"]);
    git(dir, &["commit", "-q", "-m", message]);
    git(dir, &["rev-parse", "HEAD"])
}

/// A real child repository served by the recorded peer's Git root.
fn create_child_repository(case: &Case, repository: Uuid) -> Commits {
    let work = case
        .env
        .env
        ._dir
        .path()
        .join(format!("child-work-{repository}"));
    std::fs::create_dir_all(&work).unwrap();
    git(&work, &["init", "-q", "-b", "main"]);
    let a = commit(&work, "child revision A\n", "A");
    let b = commit(&work, "child main advanced to B\n", "B");
    git(&work, &["checkout", "-q", "-b", "task"]);
    let t = commit(&work, "child task change T\n", "T");
    git(&work, &["checkout", "-q", "main"]);
    git(&work, &["merge", "-q", "--squash", "task"]);
    git(&work, &["commit", "-q", "-m", "Squash child task"]);
    let c = git(&work, &["rev-parse", "HEAD"]);
    let e = commit(&work, "later child main E\n", "E");
    let bare = case
        .env
        .env
        ._dir
        .path()
        .join("native-git/git-http-repositories")
        .join(repository.to_string());
    std::fs::create_dir_all(bare.parent().unwrap()).unwrap();
    let out = Command::new("git")
        .args(["clone", "-q", "--bare"])
        .arg(&work)
        .arg(&bare)
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    assert_ne!(c, t, "a squash delivery differs from the task tip");
    Commits { a, b, t, c, e }
}

fn file_sha256(case: &Case, repository: Uuid, commit: &str) -> String {
    use sha2::Digest as _;
    let bare = case
        .env
        .env
        ._dir
        .path()
        .join("native-git/git-http-repositories")
        .join(repository.to_string());
    let bytes = Command::new("git")
        .arg("--git-dir")
        .arg(&bare)
        .args(["cat-file", "blob", &format!("{commit}:shared.txt")])
        .output()
        .unwrap()
        .stdout;
    format!("{:x}", sha2::Sha256::digest(bytes))
}

/// The child's exact commits as the trusted peer reports them (no nested children).
fn install_child_commit(case: &Case, repository: Uuid, oid: &str) {
    case.source_inventories.lock().unwrap().insert(
        (repository, oid.to_owned()),
        json!({"repository_id":repository,"binding_generation":1,"checkout_head":oid,"submodules":[]}),
    );
}

fn modules_text() -> String {
    format!(
        "[submodule \"shared\"]\n\tpath = {PATH}\n\turl = git@example.invalid:private/shared.git\n"
    )
}

struct Parent {
    case: Case,
    child_project: Uuid,
    child_repository: Uuid,
    commits: Commits,
    child_task: Uuid,
    declaration: String,
}

/// A parent pinning child A, mapped, with a child task that blocks it.
async fn parent() -> Parent {
    parent_with(false).await
}

/// With `enrolled`, the parent's offers carry a primary Git grant so its
/// pushed results are judged before acknowledgment.
async fn parent_with(enrolled: bool) -> Parent {
    let mut case = native_offer::setup_source_features().await;
    configure_delivery(&mut case);
    if enrolled {
        std::sync::Arc::make_mut(&mut case.env.env.state.config).delivery =
            Some(aq_delivery::github::DeliveryConfig {
                git_http_socket: Some(case.env.env._dir.path().join("unused-http.sock")),
                project_allowlist: std::collections::BTreeSet::from([case.env.lineage.project_id]),
                ..Default::default()
            });
    }
    let (child_project, child_repository) = register_child(&case, true).await;
    let commits = create_child_repository(&case, child_repository);
    for oid in [&commits.a, &commits.c] {
        install_child_commit(&case, child_repository, oid);
        case.retain_fixture_child(child_project, child_repository, oid)
            .await;
    }
    let child = Child {
        project: child_project,
        repository: child_repository,
        path: PATH.into(),
        oid: commits.a.clone(),
    };
    install_parent(&case, &parent_head(), &[child], Some(&modules_text()));
    let mapping = map_all(
        &case,
        &parent_head(),
        &[Child {
            project: child_project,
            repository: child_repository,
            path: PATH.into(),
            oid: commits.a.clone(),
        }],
    )
    .await;
    Parent {
        case,
        child_project,
        child_repository,
        commits,
        child_task: Uuid::new_v4(),
        declaration: mapping[0]["declaration_sha256"]
            .as_str()
            .unwrap()
            .to_owned(),
    }
}

fn pin_request(p: &Parent, operation: Uuid, old: &str, modules: &str) -> Value {
    json!({"operation_id":operation,"parent_task_id":p.case.env.lineage.task_id,
        "child_task_id":p.child_task,"path":PATH,"old_oid":old,"modules_blob_oid":modules,
        "declaration_sha256":p.declaration,"child_repository_id":p.child_repository,
        "child_binding_generation":1})
}

async fn request_pin_update(p: &Parent, body: Value) -> (StatusCode, Value) {
    let home = p.case.env.lineage.project_id;
    owner(
        &p.case,
        "POST",
        &format!("/api/projects/{home}/submodules/pin-updates"),
        Some(body),
    )
    .await
}

/// The child task's verified protected squash delivery (merge evidence).
async fn deliver(p: &Parent, task: Uuid, project: Uuid, repository: Uuid, merge: &str) -> Uuid {
    let receipt = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO delivery_merge_evidence(operation_id,project_id,task_id,pull_request,target,
           target_ref,expected_head_sha,merge_sha,observed_at_ms) VALUES($1,$2,$3,7,$4,'refs/heads/main',$5,$6,1)",
    )
    .bind(receipt)
    .bind(project)
    .bind(task)
    .bind(json!({"git":{"repository_id":repository,"binding_generation":1}}))
    .bind(&p.commits.t)
    .bind(merge)
    .execute(&p.case.env.env.pool)
    .await
    .unwrap();
    receipt
}

async fn stored(p: &Parent) -> Value {
    let home = p.case.env.lineage.project_id;
    let task = p.case.env.lineage.task_id;
    let (status, row) = owner(
        &p.case,
        "GET",
        &format!("/api/projects/{home}/submodules/pin-updates/{task}"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{row}");
    row
}

/// Re-assess the waiting parent now instead of after the skip interval.
fn recheck(p: &Parent) {
    aq_machine_control::skip_memo::forget(p.case.env.lineage.task_id);
}

async fn refused_with(p: &Parent, cause: &str) -> (Value, i64) {
    recheck(p);
    assert!(
        poll(&p.case, 2).await.is_none(),
        "{cause}: parent stays unavailable"
    );
    let (recorded, at) = refusal(&p.case).await.expect(cause);
    assert_eq!(recorded["code"], "submodule_source");
    assert_eq!(recorded["cause"], cause, "{recorded}");
    assert_eq!(recorded["path"], PATH);
    for key in ["source", "service", "action"] {
        assert!(!recorded[key].as_str().unwrap().is_empty(), "{key}");
    }
    assert!(!recorded.to_string().contains("example.invalid"));
    let row = stored(p).await;
    assert_eq!(row["refusal"]["code"], cause, "{row}");
    assert!(row["delivered_oid"].is_null(), "nothing authorized: {row}");
    (recorded, at)
}

async fn intents_for(case: &Case, repository: Uuid) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM delivery_intents WHERE repository_id=$1")
        .bind(repository)
        .fetch_one(&case.env.env.pool)
        .await
        .unwrap()
}

/// The positive path, end to end on the server: the real dependency keeps
/// the parent unavailable, completion alone authorizes nothing, unrelated
/// receipts are ignored, and the verified squash C (not the tip T, not main
/// B or E) authorizes exactly one transition that mounts and retains C while
/// the parent still records A.
#[tokio::test]
async fn verified_squash_delivery_authorizes_one_transition_that_mounts_c() {
    let p = parent().await;
    let modules = blob(modules_text().as_bytes());
    let operation = Uuid::new_v4();
    let (status, created) =
        request_pin_update(&p, pin_request(&p, operation, &p.commits.a, &modules)).await;
    assert_eq!(status, StatusCode::OK, "{created}");
    assert!(
        created["delivered_oid"].is_null(),
        "a request authorizes nothing"
    );
    // Replaying the same request returns the same row; another one conflicts.
    let (again, replay) =
        request_pin_update(&p, pin_request(&p, operation, &p.commits.a, &modules)).await;
    assert_eq!((again, &replay), (StatusCode::OK, &created));
    let (conflict, _) =
        request_pin_update(&p, pin_request(&p, Uuid::new_v4(), &p.commits.b, &modules)).await;
    assert_eq!(conflict, StatusCode::CONFLICT);

    // Without the blocks dependency the request waits for it.
    refused_with(&p, "submodule_pin_pending").await;
    // Graph readiness keeps the parent unavailable while the child is open.
    p.case
        .blockers
        .lock()
        .unwrap()
        .push((p.child_task, "active"));
    recheck(&p);
    assert!(
        poll(&p.case, 2).await.is_none(),
        "open child blocks the parent"
    );
    assert_eq!(super::super::holds::attempts(&p.case).await, 0);
    let (project, task) = (p.case.env.lineage.project_id, p.case.env.lineage.task_id);
    let (status, work) = owner(
        &p.case,
        "GET",
        &format!("/api/human/projects/{project}/tasks/{task}/work"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{work}");
    let hold = &work["data"]["hold_observation"];
    assert_eq!(hold["code"], "task_dependency", "{work}");
    assert_eq!(hold["dependency_task_id"], json!(p.child_task), "{work}");
    assert!(stored(&p).await["delivered_oid"].is_null());

    // The child completes. Completion alone never authorizes a commit.
    p.case.blockers.lock().unwrap()[0].1 = "completed";
    let (first, at) = refused_with(&p, "submodule_delivery_unverified").await;
    // Unchanged refusals keep their last change.
    let (_, again_at) = refused_with(&p, "submodule_delivery_unverified").await;
    assert_eq!(again_at, at);
    let row_at = stored(&p).await["refused_at_ms"].clone();
    refused_with(&p, "submodule_delivery_unverified").await;
    assert_eq!(stored(&p).await["refused_at_ms"], row_at);

    // Receipts of another task, or of this task in another repository, are
    // never used.
    deliver(
        &p,
        Uuid::new_v4(),
        p.child_project,
        p.child_repository,
        &p.commits.c,
    )
    .await;
    deliver(
        &p,
        p.child_task,
        p.child_project,
        Uuid::new_v4(),
        &p.commits.c,
    )
    .await;
    let (unrelated, _) = refused_with(&p, "submodule_delivery_unverified").await;
    assert_ne!(unrelated["action"], first["action"]);
    assert!(
        unrelated["action"]
            .as_str()
            .unwrap()
            .contains("another repository or generation"),
        "{unrelated}"
    );

    // The verified squash delivery.
    let receipt = deliver(
        &p,
        p.child_task,
        p.child_project,
        p.child_repository,
        &p.commits.c,
    )
    .await;
    recheck(&p);
    let offer = poll(&p.case, 3)
        .await
        .expect("authorized parent is offered");
    let row = stored(&p).await;
    assert_eq!(row["delivered_oid"], p.commits.c.as_str(), "{row}");
    assert_eq!(row["delivery_receipt_id"], json!(receipt));
    assert_eq!(row["delivery_source"], "merge_evidence");
    assert!(row["refusal"].is_null());
    let authorized_at = row["authorized_at_ms"].clone();

    let c = setup_from(p.case, offer).await;
    let attempt = c.request.binding.attempt_id;
    let path = format!("/v1/git/grants/{attempt}/workspaces");
    let (status, bytes) = get(&c.case, &path).await;
    assert_eq!(status, 200, "{}", String::from_utf8_lossy(&bytes));
    let body: Value = serde_json::from_slice(&bytes).unwrap();
    let primary = c.case.env.frozen.project.binding.repository_id;
    let envelope = &body["submodule_pin_update_v1"];
    assert_eq!(
        envelope,
        &json!({"schema_version":1,"operation":"submodule.pin_update","operation_id":operation,
            "attempt_id":attempt,"parent_binding_generation":1,
            "payload":{"parent_repository_id":primary,"parent_commit":parent_head(),
                "modules_blob_oid":modules,"path":PATH,"old_oid":p.commits.a,
                "child_repository_id":p.child_repository,"child_binding_generation":1,
                "delivered_oid":p.commits.c,"delivery_receipt_id":receipt}}),
    );
    let w = &body["workspaces"][0];
    assert_eq!(body["workspaces"].as_array().unwrap().len(), 1);
    assert_eq!(w["project_id"], json!(p.child_project));
    assert_eq!(w["access"], "read");
    assert_eq!(w["checkout_head"], p.commits.c.as_str(), "mounts C");
    assert_eq!(w["base"], p.commits.c.as_str());
    assert_eq!(
        w["submodule_v1"]["gitlink_oid"],
        p.commits.a.as_str(),
        "the tree still records A"
    );
    for never in [&p.commits.b, &p.commits.t, &p.commits.e] {
        assert_ne!(w["checkout_head"], never.as_str());
    }
    // Both A and C are retained with the parent commit.
    let roles: Vec<(String, String)> = sqlx::query_as(
        "SELECT d.role, p.commit_oid FROM source_child_dependencies d JOIN source_child_pins p USING(export_id)
         WHERE d.task_id=$1 AND d.parent_oid=$2 ORDER BY d.role",
    )
    .bind(c.case.env.lineage.task_id)
    .bind(parent_head())
    .fetch_all(&c.case.env.env.pool)
    .await
    .unwrap();
    assert_eq!(
        roles,
        [
            ("delivered".to_owned(), p.commits.c.clone()),
            ("gitlink".to_owned(), p.commits.a.clone())
        ]
    );
    // The sandbox may launch and the grant replays byte for byte.
    grant(&c).await.unwrap();
    let (again, replay) = get(&c.case, &path).await;
    assert_eq!((again, replay), (200, bytes));
    // Exactly one authorization; the parent never publishes the child.
    let (rows, authorized): (i64, i64) = sqlx::query_as(
        "SELECT count(*), count(delivered_oid) FROM submodule_pin_updates WHERE child_task_id=$1",
    )
    .bind(p.child_task)
    .fetch_one(&c.case.env.env.pool)
    .await
    .unwrap();
    assert_eq!((rows, authorized), (1, 1));
    assert_eq!(stored_row(&c.case).await["authorized_at_ms"], authorized_at);
    assert_eq!(intents_for(&c.case, p.child_repository).await, 0);
    // The authorization is immutable.
    let changed =
        sqlx::query("UPDATE submodule_pin_updates SET delivered_oid=$2 WHERE parent_task_id=$1")
            .bind(c.case.env.lineage.task_id)
            .bind(&p.commits.e)
            .execute(&c.case.env.env.pool)
            .await;
    assert!(changed.is_err(), "authorization cannot be rewritten");
    println!(
        "{}",
        json!({"evidence":"m9-verified-squash","receipt_id":receipt,"operation_id":operation,
            "old_pin_a":p.commits.a,"child_main_b":p.commits.b,"task_tip_t":p.commits.t,
            "delivered_c":p.commits.c,"later_main_e":p.commits.e,
            "file_sha256":{"a":file_sha256(&c.case, p.child_repository, &p.commits.a),
                "b":file_sha256(&c.case, p.child_repository, &p.commits.b),
                "c":file_sha256(&c.case, p.child_repository, &p.commits.c)}})
    );
}

async fn stored_row(case: &Case) -> Value {
    let row: Value = sqlx::query_scalar(
        "SELECT to_jsonb(u) FROM submodule_pin_updates u WHERE parent_task_id=$1",
    )
    .bind(case.env.lineage.task_id)
    .fetch_one(&case.env.env.pool)
    .await
    .unwrap();
    row
}

/// A stale old pin, an untrusted receipt (a commit absent from the child
/// repository), the task tip guessed as the delivery (not on protected main),
/// a metadata change and revoked rights each preserve the waiting parent
/// with their own corrective evidence and authorize nothing.
#[tokio::test]
async fn stale_pin_untrusted_receipt_guessed_tip_metadata_and_revocation_refuse() {
    for variant in ["stale", "untrusted", "tip", "metadata", "revoked"] {
        let p = parent().await;
        let modules = blob(modules_text().as_bytes());
        let (old, sent_modules) = match variant {
            "stale" => (p.commits.b.clone(), modules.clone()),
            "metadata" => (p.commits.a.clone(), "e".repeat(40)),
            _ => (p.commits.a.clone(), modules.clone()),
        };
        let (status, created) =
            request_pin_update(&p, pin_request(&p, Uuid::new_v4(), &old, &sent_modules)).await;
        assert_eq!(status, StatusCode::OK, "{variant}: {created}");
        p.case
            .blockers
            .lock()
            .unwrap()
            .push((p.child_task, "completed"));
        let delivered = match variant {
            "untrusted" => "9".repeat(40),
            "tip" => p.commits.t.clone(),
            _ => p.commits.c.clone(),
        };
        deliver(
            &p,
            p.child_task,
            p.child_project,
            p.child_repository,
            &delivered,
        )
        .await;
        if variant == "revoked" {
            sqlx::query("UPDATE project_execution_bindings SET revision=revision+1, binding=jsonb_set(binding,'{ceilings,permissions}','[]') WHERE project_id=$1")
                .bind(p.child_project).execute(&p.case.env.env.pool).await.unwrap();
        }
        let cause = match variant {
            "stale" => "submodule_pin_conflict",
            "untrusted" | "tip" => "submodule_delivery_unverified",
            "metadata" => "submodule_metadata_changed",
            _ => "submodule_unauthorized",
        };
        recheck(&p);
        assert!(poll(&p.case, 2).await.is_none(), "{variant}");
        let (recorded, _) = refusal(&p.case).await.expect(variant);
        assert_eq!(recorded["cause"], cause, "{variant}: {recorded}");
        let row = stored(&p).await;
        assert!(row["delivered_oid"].is_null(), "{variant}: {row}");
        let action = recorded["action"].as_str().unwrap();
        match variant {
            "untrusted" => assert!(action.contains("is not present"), "{action}"),
            "tip" => assert!(action.contains("not contained in protected"), "{action}"),
            "stale" => assert!(action.contains("not the expected old pin"), "{action}"),
            _ => {}
        }
        // The parent's work is preserved: no source row was replaced by a
        // delivered mount, and nothing of the child was published.
        let delivered_mounts: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM task_workspace_submodule_sources WHERE task_id=$1 AND delivered_oid IS NOT NULL",
        )
        .bind(p.case.env.lineage.task_id)
        .fetch_one(&p.case.env.env.pool)
        .await
        .unwrap();
        assert_eq!(delivered_mounts, 0, "{variant}");
        assert_eq!(intents_for(&p.case, p.child_repository).await, 0);
    }
}

/// Withdrawing an authorized pin update invalidates the sealed plan: the
/// delivered mount is never served again, and the next assignment
/// re-derives the ordinary child at A.
#[tokio::test]
async fn withdrawing_the_authorization_invalidates_the_sealed_plan() {
    let p = parent().await;
    let modules = blob(modules_text().as_bytes());
    let (status, _) =
        request_pin_update(&p, pin_request(&p, Uuid::new_v4(), &p.commits.a, &modules)).await;
    assert_eq!(status, StatusCode::OK);
    p.case
        .blockers
        .lock()
        .unwrap()
        .push((p.child_task, "completed"));
    deliver(
        &p,
        p.child_task,
        p.child_project,
        p.child_repository,
        &p.commits.c,
    )
    .await;
    recheck(&p);
    let offer = poll(&p.case, 3).await.expect("offered");
    let c = setup_from(p.case, offer).await;
    let attempt = c.request.binding.attempt_id;
    let path = format!("/v1/git/grants/{attempt}/workspaces");
    assert_eq!(get(&c.case, &path).await.0, 200);
    let home = c.case.env.lineage.project_id;
    let task = c.case.env.lineage.task_id;
    let (status, withdrawn) = owner(
        &c.case,
        "DELETE",
        &format!("/api/projects/{home}/submodules/pin-updates/{task}"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{withdrawn}");
    assert_eq!(get(&c.case, &path).await.0, 409, "stale sealed plan");
    assert!(grant(&c).await.is_err());
}

/// A pushed parent result never changes a pin (M9b): only aq-git's trusted
/// candidate applies the sealed A -> C transition. A direct edit to B, a
/// changed `.gitmodules`, the task tip T and even the authorized C are
/// refused with precise evidence; an unchanged ordinary link is acknowledged.
#[tokio::test]
async fn parent_results_never_push_a_pin_change() {
    let p = parent_with(true).await;
    let modules = blob(modules_text().as_bytes());
    let (status, _) =
        request_pin_update(&p, pin_request(&p, Uuid::new_v4(), &p.commits.a, &modules)).await;
    assert_eq!(status, StatusCode::OK);
    p.case
        .blockers
        .lock()
        .unwrap()
        .push((p.child_task, "completed"));
    deliver(
        &p,
        p.child_task,
        p.child_project,
        p.child_repository,
        &p.commits.c,
    )
    .await;
    recheck(&p);
    let offer = poll(&p.case, 3).await.expect("offered");
    let c = setup_from(p.case, offer).await;
    grant(&c).await.unwrap();
    let granted: i64 =
        sqlx::query_scalar("SELECT count(*) FROM delivery_git_grants WHERE attempt_id=$1")
            .bind(c.request.binding.attempt_id)
            .fetch_one(&c.case.env.env.pool)
            .await
            .unwrap();
    assert_eq!(granted, 1, "enrolled parent carries a primary Git grant");
    let task_ref = aq_delivery::commands::task_branch(c.case.env.lineage.task_id);
    let node = auth(&c).await;
    let child = |oid: &str| Child {
        project: p.child_project,
        repository: p.child_repository,
        path: PATH.into(),
        oid: oid.to_owned(),
    };
    let acknowledge = |head: String| {
        let (state, node, task_ref) = (&c.case.env.env.state, &node, &task_ref);
        let attempt = c.request.binding.attempt_id;
        async move {
            let mut headers = axum::http::HeaderMap::new();
            headers.insert("aq-pushed-ref", task_ref.parse().unwrap());
            headers.insert("aq-pushed-head", head.parse().unwrap());
            aq_server::test_support::lfs_require_pushed(
                state,
                node,
                (attempt, Uuid::new_v4(), Uuid::new_v4()),
                &headers,
            )
            .await
        }
    };
    let text = modules_text();
    let changed_text = text.replace("private/shared", "private/elsewhere");
    for (head, oid, text, accepted) in [
        ("1".repeat(40), p.commits.a.clone(), text.as_str(), true),
        ("2".repeat(40), p.commits.b.clone(), text.as_str(), false),
        (
            "3".repeat(40),
            p.commits.c.clone(),
            changed_text.as_str(),
            false,
        ),
        ("4".repeat(40), p.commits.t.clone(), text.as_str(), false),
        ("5".repeat(40), p.commits.c.clone(), text.as_str(), false),
        ("6".repeat(40), p.commits.a.clone(), text.as_str(), true),
    ] {
        install_parent(&c.case, &head, &[child(&oid)], Some(text));
        let judged = acknowledge(head.clone()).await;
        assert_eq!(judged.is_ok(), accepted, "{head} -> {oid}: {judged:?}");
        if let Err(error) = judged {
            let detail = format!("{error:?}");
            assert!(detail.contains("pushed work is kept"), "{detail}");
            assert!(detail.contains(&head), "{detail}");
        }
    }
    let row = stored_row(&c.case).await;
    assert_eq!(row["refusal"]["code"], "submodule_pin_conflict", "{row}");
    assert_eq!(
        row["delivered_oid"],
        p.commits.c.as_str(),
        "authorization kept"
    );
}
