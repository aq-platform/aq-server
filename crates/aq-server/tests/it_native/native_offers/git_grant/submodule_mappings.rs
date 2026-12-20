//! Git submodules M7 over disposable PostgreSQL state and recorded aq-git
//! peers: owner mappings of declared parent paths, standing read shares,
//! actionable refusals, revocation and the merge guard. Real worker decoding,
//! containers and upstream forges are outside this binary.
use super::source_inventories::{Prepared, get, grant, setup_from, ungranted};
use crate::common::{
    native_offer::{self, Case},
    selection::call,
};
use axum::{
    body::{Body, to_bytes},
    http::{Request, StatusCode},
};
use serde_json::{Value, json};
use sha1::Digest as _;
use std::sync::Arc;
use tower::ServiceExt;
use uuid::Uuid;

/// The parent's main head, and every child's current main in the recorded
/// peer ("B"): a child is never checked out at it.
fn main_head() -> String {
    "a".repeat(40)
}
/// The commit the parent's gitlink pins for child `i` ("A").
fn gitlink(i: usize) -> String {
    format!("{:02x}", 0xc0 + i).repeat(20)
}
pub(super) fn blob(bytes: &[u8]) -> String {
    let mut hash = sha1::Sha1::new();
    hash.update(format!("blob {}\0", bytes.len()).as_bytes());
    hash.update(bytes);
    hash.finalize().iter().map(|b| format!("{b:02x}")).collect()
}

pub(super) struct Child {
    pub(super) project: Uuid,
    pub(super) repository: Uuid,
    pub(super) path: String,
    pub(super) oid: String,
}

/// A registered child project with its own verified repository binding. With
/// `share`, its binding grants the parent standing `workspace.share.read`.
pub(super) async fn register_child(case: &Case, share: bool) -> (Uuid, Uuid) {
    let pool = &case.env.env.pool;
    let home = case.env.lineage.project_id;
    let (binding, observation): (Value, Value) = sqlx::query_as(
        "SELECT binding,binding_observation FROM project_execution_bindings WHERE project_id=$1",
    )
    .bind(home)
    .fetch_one(pool)
    .await
    .unwrap();
    let (project, repository) = (Uuid::new_v4(), Uuid::new_v4());
    let mut b = binding;
    b["project_id"] = json!(project);
    b["name"] = json!(format!("child-{project}"));
    b["repository_id"] = json!(repository);
    b["repository_binding_generation"] = json!(1);
    b["ceilings"]["permissions"] = if share {
        json!([{"operation":"workspace.share.read","scope_reference":format!("project:{home}")}])
    } else {
        json!([])
    };
    let mut o = observation;
    o["repository_id"] = json!(repository);
    o["repository_generation"] = json!(1);
    sqlx::query("INSERT INTO project_execution_bindings(project_id,revision,binding,validated_at_ms,binding_observation) VALUES($1,1,$2,1,$3)")
        .bind(project).bind(b).bind(o).execute(pool).await.unwrap();
    (project, repository)
}

fn modules_text(children: &[Child]) -> String {
    children
        .iter()
        .enumerate()
        .map(|(i, c)| {
            format!(
                "[submodule \"child{i}\"]\n\tpath = {}\n\turl = git@example.invalid:private/child{i}.git\n",
                c.path
            )
        })
        .collect()
}

/// The parent commit's facts as the trusted peer reads them from its tree.
pub(super) fn install_parent(case: &Case, head: &str, children: &[Child], text: Option<&str>) {
    let primary = case.env.frozen.project.binding.repository_id;
    let mut inventory = json!({"repository_id":primary,"binding_generation":1,"checkout_head":head,"submodules":[]});
    if let Some(text) = text {
        let blob = blob(text.as_bytes());
        inventory["modules_v1"] = json!({"blob_oid":blob,"text":text});
        inventory["submodules"] = children
            .iter()
            .map(|c| {
                json!({"submodule_v1":{"parent_repository_id":primary,"parent_commit":head,
                "modules_blob_oid":blob,"path":c.path,"gitlink_oid":c.oid}})
            })
            .collect();
    }
    case.source_inventories
        .lock()
        .unwrap()
        .insert((primary, head.into()), inventory);
}
/// The child repository holds commit A (its main has moved on to B).
fn install_child(case: &Case, child: &Child, nested: bool) {
    let submodules = if nested {
        json!([{"submodule_v1":{"parent_repository_id":child.repository,"parent_commit":child.oid,
            "modules_blob_oid":"d".repeat(40),"path":"inner","gitlink_oid":"e".repeat(40)}}])
    } else {
        json!([])
    };
    case.source_inventories.lock().unwrap().insert(
        (child.repository, child.oid.clone()),
        json!({"repository_id":child.repository,"binding_generation":1,"checkout_head":child.oid,"submodules":submodules}),
    );
}

pub(super) async fn owner(
    case: &Case,
    method: &str,
    path: &str,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let app = aq_server::build_admin_router(case.env.env.state.clone());
    if method != "DELETE" {
        return call(&app, path, body, "owner@localhost").await;
    }
    let response = app
        .oneshot(
            Request::delete(path)
                .header("X-AQ-Request", "1")
                .header("x-aq-dev-email", "owner@localhost")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status();
    let bytes = to_bytes(response.into_body(), 1 << 20).await.unwrap();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

/// The owner flow: validate the exact parent commit, then map each declared
/// path with the reviewed declaration identity the check reported.
pub(super) async fn map_all(case: &Case, head: &str, children: &[Child]) -> Vec<Value> {
    let home = case.env.lineage.project_id;
    let (status, report) = owner(
        case,
        "POST",
        &format!("/api/projects/{home}/submodules/check"),
        Some(json!({"commit":head})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{report}");
    let mut mapped = Vec::new();
    for c in children {
        let item = report["children"]
            .as_array()
            .unwrap()
            .iter()
            .find(|i| i["path"] == c.path.as_str())
            .unwrap_or_else(|| panic!("{report}"));
        assert_eq!(item["status"], "blocked");
        assert_eq!(item["refusal"]["code"], "submodule_unregistered");
        assert_eq!(item["gitlink_oid"], c.oid.as_str());
        let (status, mapping) = owner(
            case,
            "POST",
            &format!("/api/projects/{home}/submodules"),
            Some(
                json!({"path":c.path,"declaration_sha256":item["declaration_sha256"],
                "child_project_id":c.project,"repository_id":c.repository,"binding_generation":1}),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{mapping}");
        mapped.push(mapping);
    }
    mapped
}

pub(super) fn configure_delivery(case: &mut Case) {
    Arc::make_mut(&mut case.env.env.state.config).delivery =
        Some(aq_delivery::github::DeliveryConfig {
            git_http_socket: Some(case.env.env._dir.path().join("unused-http.sock")),
            task_allowlist: Some(Default::default()),
            ..Default::default()
        });
}

/// Poll with workspace expansion until the task is offered, or `None`.
pub(super) async fn poll(
    case: &Case,
    attempts: usize,
) -> Option<aq_admission::startup::NativeOffer> {
    for _ in 0..attempts {
        let response = aq_server::build_worker_router(case.env.env.state.clone())
            .oneshot(
                Request::post("/v1/worker/profiled/poll")
                    .header(
                        "authorization",
                        format!("Bearer {}", case.env.env.credential),
                    )
                    .header("aq-workspace-expansion", "1")
                    .header("content-type", "application/json")
                    .body(Body::from(serde_json::to_vec(&case.request).unwrap()))
                    .unwrap(),
            )
            .await
            .unwrap();
        let status = response.status();
        let bytes = to_bytes(response.into_body(), 2_097_152).await.unwrap();
        assert_eq!(status, 200, "{}", String::from_utf8_lossy(&bytes));
        let body: Value = serde_json::from_slice(&bytes).unwrap();
        if !body["body"]["offers"].as_array().unwrap().is_empty() {
            let page =
                aq_profiled_state::git_author::decode_poll_reply(&bytes, &case.request).unwrap();
            return Some(page.offers[0].native.clone());
        }
        native_offer::assembled(case).await;
    }
    None
}

pub(super) async fn refusal(case: &Case) -> Option<(Value, i64)> {
    sqlx::query_as("SELECT refusal,recorded_at_ms FROM task_offer_refusals WHERE task_id=$1")
        .bind(case.env.lineage.task_id)
        .fetch_optional(&case.env.env.pool)
        .await
        .unwrap()
}
async fn child_rows(case: &Case) -> i64 {
    sqlx::query_scalar(
        "SELECT count(*) FROM task_workspace_sources WHERE home_project_id=$1 AND task_id=$2",
    )
    .bind(case.env.lineage.project_id)
    .bind(case.env.lineage.task_id)
    .fetch_one(&case.env.env.pool)
    .await
    .unwrap()
}

/// A parent with `n` mapped private children, offered and prepared.
async fn offered_parent(n: usize) -> (Prepared, Vec<Child>, Vec<Value>) {
    let mut case = native_offer::setup_source_features().await;
    configure_delivery(&mut case);
    let mut children = Vec::new();
    for i in 0..n {
        let (project, repository) = register_child(&case, true).await;
        let child = Child {
            project,
            repository,
            path: format!("deps/shared{i}"),
            oid: gitlink(i),
        };
        install_child(&case, &child, false);
        case.retain_fixture_child(child.project, child.repository, &child.oid)
            .await;
        children.push(child);
    }
    let head = main_head();
    install_parent(&case, &head, &children, Some(&modules_text(&children)));
    let mappings = map_all(&case, &head, &children).await;
    let offer = poll(&case, 4).await.expect("mapped children are offered");
    (setup_from(case, offer).await, children, mappings)
}

#[tokio::test]
async fn six_mapped_private_children_mount_their_gitlinks_after_child_main_advances() {
    let (c, children, mappings) = offered_parent(6).await;
    let ids: std::collections::BTreeSet<_> = mappings
        .iter()
        .map(|m| m["mapping_id"].to_string())
        .collect();
    assert_eq!(ids.len(), 6, "independent mapping identities");
    let attempt = c.request.binding.attempt_id;
    let (status, bytes) = get(&c.case, &format!("/v1/git/grants/{attempt}/workspaces")).await;
    assert_eq!(status, 200, "{}", String::from_utf8_lossy(&bytes));
    let body: Value = serde_json::from_slice(&bytes).unwrap();
    let workspaces = body["workspaces"].as_array().unwrap();
    assert_eq!(workspaces.len(), 6);
    let primary = c.case.env.frozen.project.binding.repository_id;
    for child in &children {
        let w = workspaces
            .iter()
            .find(|w| w["project_id"] == json!(child.project))
            .unwrap();
        assert_eq!(w["access"], "read");
        assert_eq!(w["repository_id"], json!(child.repository));
        assert_eq!(w["binding_generation"], 1);
        assert_eq!(w["checkout_head"], child.oid.as_str());
        assert_eq!(w["base"], child.oid.as_str());
        assert_ne!(
            w["checkout_head"],
            main_head().as_str(),
            "never the child's main"
        );
        let link = &w["submodule_v1"];
        assert_eq!(link["path"], child.path.as_str());
        assert_eq!(link["gitlink_oid"], child.oid.as_str());
        assert_eq!(link["parent_repository_id"], json!(primary));
        assert_eq!(link["parent_commit"], main_head().as_str());
        assert!(w.get("lfs_v1").is_none());
    }
    // Standing authority: no pending request, owner decision or per-attempt row.
    let pool = &c.case.env.env.pool;
    let (pending, decided, per_attempt): (i64, i64, i64) = sqlx::query_as(
        "SELECT count(*) FILTER (WHERE state<>'approved'), count(approved_by), count(requested_attempt_id)
         FROM task_workspace_sources WHERE home_project_id=$1 AND task_id=$2",
    )
    .bind(c.case.env.lineage.project_id)
    .bind(c.case.env.lineage.task_id)
    .fetch_one(pool)
    .await
    .unwrap();
    assert_eq!((pending, decided, per_attempt), (0, 0, 0));
    let standing: i64 = sqlx::query_scalar(
        "SELECT count(DISTINCT mapping_id) FROM task_workspace_submodule_sources WHERE task_id=$1",
    )
    .bind(c.case.env.lineage.task_id)
    .fetch_one(pool)
    .await
    .unwrap();
    assert_eq!(standing, 6);
    // The sandbox may launch: the initial grant is issued.
    grant(&c).await.unwrap();
    let (again, replay) = get(&c.case, &format!("/v1/git/grants/{attempt}/workspaces")).await;
    assert_eq!((again, replay), (200, bytes));
}

/// Each variant refuses before any checkout with its own cause, names the
/// path, OID, source, service and action, and is not recorded again while
/// unchanged.
#[tokio::test]
async fn unauthorized_unavailable_layout_and_metadata_refusals_are_distinct_and_deduplicated() {
    for variant in ["unauthorized", "unavailable", "layout", "metadata"] {
        let mut case = native_offer::setup_source_features().await;
        configure_delivery(&mut case);
        let (project, repository) = register_child(&case, true).await;
        let child = Child {
            project,
            repository,
            path: "deps/shared".into(),
            oid: gitlink(0),
        };
        let children = [child];
        if variant != "unavailable" {
            install_child(&case, &children[0], variant == "layout");
        }
        let head = main_head();
        let text = modules_text(&children);
        install_parent(&case, &head, &children, Some(&text));
        // The check route reports the unregistered path before mapping.
        let home = case.env.lineage.project_id;
        let (_, report) = owner(
            &case,
            "POST",
            &format!("/api/projects/{home}/submodules/check"),
            Some(json!({"commit":head})),
        )
        .await;
        let identity = report["children"][0]["declaration_sha256"].clone();
        let (status, _) = owner(&case, "POST", &format!("/api/projects/{home}/submodules"),
            Some(json!({"path":"deps/shared","declaration_sha256":identity,"child_project_id":project,"repository_id":repository,"binding_generation":1}))).await;
        assert_eq!(status, StatusCode::OK);
        match variant {
            "unauthorized" => {
                sqlx::query("UPDATE project_execution_bindings SET revision=revision+1, binding=jsonb_set(binding,'{ceilings,permissions}','[]') WHERE project_id=$1")
                    .bind(project).execute(&case.env.env.pool).await.unwrap();
            }
            "metadata" => {
                // The URL changed in a new parent commit's declaration: the
                // reviewed identity no longer matches, and the URL itself is
                // never used to reach anything.
                let changed = text.replace("private/child0", "elsewhere/child0");
                install_parent(&case, &head, &children, Some(&changed));
            }
            _ => {}
        }
        assert!(poll(&case, 3).await.is_none(), "{variant}");
        let (recorded, at) = refusal(&case).await.expect(variant);
        let expected = match variant {
            "unauthorized" => "submodule_unauthorized",
            "unavailable" => "submodule_revision_unavailable",
            "layout" => "submodule_layout_unsupported",
            _ => "submodule_metadata_changed",
        };
        assert_eq!(recorded["code"], "submodule_source", "{variant}");
        assert_eq!(recorded["cause"], expected, "{variant}: {recorded}");
        assert_eq!(recorded["path"], "deps/shared");
        assert_eq!(recorded["required_oid"], gitlink(0).as_str());
        for key in ["source", "service", "action"] {
            assert!(
                !recorded[key].as_str().unwrap().is_empty(),
                "{variant} {key}"
            );
        }
        assert!(
            !recorded.to_string().contains("example.invalid"),
            "no URL is surfaced"
        );
        // No incomplete checkout: no child source row exists.
        assert_eq!(child_rows(&case).await, 0, "{variant}");
        // An unchanged refusal keeps its last change time.
        assert!(poll(&case, 1).await.is_none());
        assert_eq!(refusal(&case).await.unwrap().1, at, "{variant}");
        // The validation path reports the same cause for the path.
        let (_, report) = owner(
            &case,
            "POST",
            &format!("/api/projects/{home}/submodules/check"),
            Some(json!({"commit":head})),
        )
        .await;
        assert_eq!(
            report["children"][0]["refusal"]["code"], expected,
            "{variant}: {report}"
        );
    }
}

/// An unmapped path refuses; mapping it re-evaluates the waiting task once
/// and the next assignment proceeds with the child.
#[tokio::test]
async fn unregistered_child_waits_and_restoring_the_mapping_rechecks_once() {
    let mut case = native_offer::setup_source_features().await;
    configure_delivery(&mut case);
    let (project, repository) = register_child(&case, true).await;
    let children = [Child {
        project,
        repository,
        path: "deps/shared".into(),
        oid: gitlink(0),
    }];
    install_child(&case, &children[0], false);
    case.retain_fixture_child(
        children[0].project,
        children[0].repository,
        &children[0].oid,
    )
    .await;
    let head = main_head();
    install_parent(&case, &head, &children, Some(&modules_text(&children)));
    // A URL or the task itself establishes nothing: without a mapping the
    // task waits with an actionable reason.
    assert!(poll(&case, 2).await.is_none());
    let (recorded, _) = refusal(&case).await.unwrap();
    assert_eq!(recorded["cause"], "submodule_unregistered");
    assert!(recorded["action"].as_str().unwrap().contains("/submodules"));
    assert_eq!(child_rows(&case).await, 0);
    map_all(&case, &head, &children).await;
    assert!(
        refusal(&case).await.is_none(),
        "configuration change clears the wait"
    );
    let offer = poll(&case, 3).await.expect("rechecked after mapping");
    let c = setup_from(case, offer).await;
    let attempt = c.request.binding.attempt_id;
    let (status, bytes) = get(&c.case, &format!("/v1/git/grants/{attempt}/workspaces")).await;
    assert_eq!(status, 200, "{}", String::from_utf8_lossy(&bytes));
    let body: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(body["workspaces"][0]["checkout_head"], gitlink(0).as_str());
}

/// Warm reuse never keeps stale authority: share revocation, rebinding and
/// mapping removal each invalidate the live grant, and restoring the share
/// does not revive the old pin.
#[tokio::test]
async fn revocation_rebinding_and_unmapping_invalidate_warm_reuse_and_resume() {
    let (c, children, mappings) = offered_parent(1).await;
    let pool = &c.case.env.env.pool;
    let attempt = c.request.binding.attempt_id;
    let path = format!("/v1/git/grants/{attempt}/workspaces");
    assert_eq!(get(&c.case, &path).await.0, 200);
    let child = &children[0];
    sqlx::query("UPDATE project_execution_bindings SET revision=revision+1, binding=jsonb_set(binding,'{ceilings,permissions}','[]') WHERE project_id=$1")
        .bind(child.project).execute(pool).await.unwrap();
    assert_eq!(get(&c.case, &path).await.0, 409, "revoked share");
    assert!(grant(&c).await.is_err());
    let home = c.case.env.lineage.project_id;
    sqlx::query("UPDATE project_execution_bindings SET revision=revision+1, binding=jsonb_set(binding,'{ceilings,permissions}',$2) WHERE project_id=$1")
        .bind(child.project)
        .bind(json!([{"operation":"workspace.share.read","scope_reference":format!("project:{home}")}]))
        .execute(pool).await.unwrap();
    assert_eq!(
        get(&c.case, &path).await.0,
        409,
        "restored share never revives the old pin"
    );
    // Rebinding the child to another generation makes the mapping unauthorized.
    sqlx::query("UPDATE project_execution_bindings SET revision=revision+1, binding=jsonb_set(binding,'{repository_binding_generation}','2') WHERE project_id=$1")
        .bind(child.project).execute(pool).await.unwrap();
    let (_, report) = owner(
        &c.case,
        "POST",
        &format!("/api/projects/{home}/submodules/check"),
        Some(json!({"commit":main_head()})),
    )
    .await;
    assert_eq!(
        report["children"][0]["refusal"]["code"], "submodule_unauthorized",
        "{report}"
    );
    // Unmapping removes the standing task source in the same transaction.
    let mapping = mappings[0]["mapping_id"].as_str().unwrap();
    let (status, removed) = owner(
        &c.case,
        "DELETE",
        &format!("/api/projects/{home}/submodules/{mapping}"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{removed}");
    assert_eq!(removed["revoked_tasks"], 1);
    assert_eq!(child_rows(&c.case).await, 0);
    assert_eq!(get(&c.case, &path).await.0, 409);
    assert!(grant(&c).await.is_err());
    ungranted(&c).await;
}

/// A parent commit without gitlinks keeps the ordinary representation even
/// when its project has mappings.
#[tokio::test]
async fn plain_parent_commit_keeps_the_ordinary_offer_beside_configured_mappings() {
    let mut case = native_offer::setup_source_features().await;
    configure_delivery(&mut case);
    let (project, repository) = register_child(&case, true).await;
    let children = [Child {
        project,
        repository,
        path: "deps/shared".into(),
        oid: gitlink(0),
    }];
    install_child(&case, &children[0], false);
    case.retain_fixture_child(
        children[0].project,
        children[0].repository,
        &children[0].oid,
    )
    .await;
    let head = main_head();
    install_parent(&case, &head, &children, Some(&modules_text(&children)));
    map_all(&case, &head, &children).await;
    // The next parent commit drops the child entirely.
    install_parent(&case, &head, &[], None);
    let offer = poll(&case, 3).await.expect("plain offer");
    assert_eq!(child_rows(&case).await, 0);
    let c = setup_from(case, offer).await;
    grant(&c).await.unwrap();
}

/// When the returned branch would merge a main that adds a gitlink or an
/// LFS rule, the plan carries a merge guard: the stale grant cannot launch
/// and its workspace grant is refused, while nothing is granted.
#[tokio::test]
async fn merge_guard_refuses_launch_of_a_stale_plan() {
    let (c, _, _) = offered_parent(1).await;
    let attempt = c.request.binding.attempt_id;
    sqlx::query("UPDATE task_workspace_offer_fences SET scope=jsonb_set(scope,'{source_extensions,merge_v1}',$2) WHERE attempt_id=$1")
        .bind(attempt)
        .bind(json!({"lease":"b".repeat(40),"main":main_head()}))
        .execute(&c.case.env.env.pool)
        .await
        .unwrap();
    let (status, bytes) = get(&c.case, &format!("/v1/git/grants/{attempt}/workspaces")).await;
    assert_eq!(status, 409);
    let body: Value = serde_json::from_slice(&bytes).unwrap();
    assert!(
        body["message"]
            .as_str()
            .unwrap()
            .contains("preserve the merged candidate"),
        "{body}"
    );
    assert!(grant(&c).await.is_err());
    ungranted(&c).await;
}
