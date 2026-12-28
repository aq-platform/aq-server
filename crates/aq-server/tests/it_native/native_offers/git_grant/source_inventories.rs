//! Recorded peer doubles exercise the actual publication, preparation, renewal
//! and authenticated transfer routes. Real worker decoding is a separate owner.
use crate::common::native_offer::{self, Case};
use aq_admission::transport::Renew;
use aq_admission::{
    Digest, control::InitialGrantDelivery, startup::NativeOffer, transport::Prepare,
};
use aq_delivery::git_grant::fake::git;
use aq_server::profiled_execution::renewal;
use aq_server::{
    profiled_execution::initial_grant,
    worker_api::{self, AuthenticatedNode},
};
use axum::{
    body::{Body, to_bytes},
    http::Request,
};
use futures_util::StreamExt;
use serde_json::{Value, json};
use std::sync::Arc;
use tower::ServiceExt;
use uuid::Uuid;

pub(super) struct Prepared {
    pub(super) case: Case,
    pub(super) request: Prepare,
    clock: Arc<std::sync::atomic::AtomicI64>,
}
pub(super) async fn auth(c: &Prepared) -> AuthenticatedNode {
    let mut headers = axum::http::HeaderMap::new();
    headers.insert(
        "authorization",
        format!("Bearer {}", c.case.env.env.credential)
            .parse()
            .unwrap(),
    );
    worker_api::authenticate_context(&c.case.env.env.state, &headers)
        .await
        .unwrap()
}
pub(super) async fn setup_from(mut case: Case, offer: NativeOffer) -> Prepared {
    let (_, _, request, clock) = native_offer::prepare_request(&mut case, &offer).await;
    Prepared {
        case,
        request,
        clock,
    }
}
pub(super) async fn grant(
    c: &Prepared,
) -> Result<InitialGrantDelivery, aq_server::error::AppError> {
    initial_grant::prepare(
        &c.case.env.env.state,
        &auth(c).await,
        &c.request,
        Uuid::new_v4(),
    )
    .await
}
pub(super) async fn ungranted(c: &Prepared) {
    let hot: Value =
        sqlx::query_scalar("SELECT state FROM profiled_authority_hot WHERE attempt_id=$1")
            .bind(c.request.binding.attempt_id)
            .fetch_one(&c.case.env.env.pool)
            .await
            .unwrap();
    assert_eq!(hot["status"], "preparing");
    assert!(hot["grant"].is_null());
}
pub(super) async fn get(case: &Case, path: &str) -> (u16, Vec<u8>) {
    let response = request_object(case, path).await;
    (
        response.status().as_u16(),
        to_bytes(response.into_body(), 2_097_152)
            .await
            .unwrap()
            .to_vec(),
    )
}
async fn request_object(case: &Case, path: &str) -> axum::response::Response {
    let response = aq_server::build_worker_router(case.env.env.state.clone())
        .oneshot(
            Request::get(path)
                .header(
                    "authorization",
                    format!("Bearer {}", case.env.env.credential),
                )
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    if path.contains("/workspaces/lfs/") {
        assert_lfs_response_policy(&response);
    }
    response
}

fn assert_lfs_response_policy(response: &axum::response::Response) {
    // The pinned native worker checks this before consuming any LFS bytes.
    assert_eq!(response.headers()["aq-source-api-version"], "1");
    assert_eq!(response.headers()["cache-control"], "no-store");
    assert_eq!(
        response
            .headers()
            .get_all("aq-source-api-version")
            .iter()
            .count(),
        1
    );
}

#[tokio::test]
async fn lfs_reads_negotiate_the_pinned_worker_response_policy() {
    let (c, descriptor) = setup_feature_offer(false).await;
    let attempt = c.request.binding.attempt_id;
    let repository = descriptor["repository_id"].as_str().unwrap();
    let manifest = descriptor["manifest_sha256"].as_str().unwrap();
    let head = descriptor["checkout_head"].as_str().unwrap();
    let object = native_offer::lfs_fixture_bytes();
    let digest = Digest::of(&object);
    let prefix = format!("/v1/git/grants/{attempt}/workspaces/lfs/{repository}");
    for path in [
        format!("{prefix}/{manifest}"),
        format!(
            "{prefix}/{}/object?binding_generation=1&checkout_head={head}&size={}",
            digest.as_str(),
            object.len()
        ),
    ] {
        let response = request_object(&c.case, &path).await;
        assert_eq!(response.status(), 200);
        assert_lfs_response_policy(&response);
        assert!(
            !to_bytes(response.into_body(), 2_097_152)
                .await
                .unwrap()
                .is_empty()
        );
    }
}
fn install_inventory(
    case: &Case,
    repository: Uuid,
    head: &str,
    children: Vec<Value>,
    lfs: bool,
) -> Option<Value> {
    let descriptor = if lfs {
        let object = native_offer::lfs_fixture_bytes();
        let digest = Digest::of(&object);
        let entries:Vec<_>=(0..400).map(|i|json!({"path":format!("design/asset {i}.bin"),"mode":"100644","blob_oid":"b".repeat(40),"sha256":digest,"size":object.len()})).collect();
        let bytes=serde_json::to_vec(&json!({"repository_id":repository,"binding_generation":1,"checkout_head":head,"entries":entries})).unwrap();
        assert!(bytes.len() > 32768);
        let digest = Digest::of(&bytes);
        let descriptor = json!({"repository_id":repository,"binding_generation":1,"checkout_head":head,"manifest_sha256":digest,"manifest_size":bytes.len()});
        case.lfs_manifests
            .lock()
            .unwrap()
            .insert(digest.as_str().into(), bytes);
        Some(descriptor)
    } else {
        None
    };
    case.source_inventories.lock().unwrap().insert((repository,head.into()),json!({"repository_id":repository,"binding_generation":1,"checkout_head":head,"lfs_v1":descriptor,"submodules":children}));
    descriptor
}
async fn setup_feature_offer(children: bool) -> (Prepared, Value) {
    setup_feature_offer_with(children, true, true).await
}
async fn setup_feature_offer_with(
    children: bool,
    primary_lfs: bool,
    enrolled: bool,
) -> (Prepared, Value) {
    setup_sources(children, primary_lfs, enrolled, false).await
}
/// A read-only LFS child beside a writable source that also tracks LFS.
async fn setup_read_only_lfs_offer() -> (Prepared, Value) {
    setup_sources(true, true, true, true).await
}
async fn setup_sources(
    children: bool,
    primary_lfs: bool,
    enrolled: bool,
    writable_lfs_sibling: bool,
) -> (Prepared, Value) {
    let (mut case, descriptor) =
        source_case(children, true, primary_lfs, writable_lfs_sibling).await;
    enroll(&mut case, enrolled);
    let offer = feature_offer(&case, true).await;
    let c = setup_from(case, offer).await;
    (c, descriptor)
}
/// The source fixture before any poll: with `children`, a mapped direct
/// child (tracking LFS when `child_lfs`) beside an ordinary read-only
/// sibling; a primary LFS inventory with `primary_lfs`.
async fn source_case(
    children: bool,
    child_lfs: bool,
    primary_lfs: bool,
    writable_lfs_sibling: bool,
) -> (Case, Value) {
    let case = native_offer::setup_source_features().await;
    let primary = case.env.frozen.project.binding.repository_id;
    let primary_head = "a".repeat(40);
    let mut links = Vec::new();
    let mut mapped = Vec::new();
    if children {
        // Distinct disposable projects/repositories; ordinary read-only source
        // remains a sibling view beside the direct registered child.
        for child in [true, false] {
            // The direct child is a registered project whose path is mapped below.
            let (project, repository) = if child {
                super::submodule_mappings::register_child(&case, true).await
            } else {
                let (project, repository) = (Uuid::new_v4(), Uuid::new_v4());
                sqlx::query("INSERT INTO project_execution_bindings(project_id,revision,binding,validated_at_ms,binding_observation) VALUES($1,1,jsonb_build_object('enabled',true,'repository_id',$2::text,'repository_binding_generation',1),1,'{}')")
                    .bind(project).bind(repository.to_string()).execute(&case.env.env.pool).await.unwrap();
                (project, repository)
            };
            let access = if !child && writable_lfs_sibling {
                "write"
            } else {
                "read"
            };
            sqlx::query("INSERT INTO task_workspace_sources(home_project_id,task_id,target_project_id,project_revision,repository_id,binding_generation,commit_oid,access,state) VALUES($1,$2,$3,1,$4,1,$5,$6,'approved')")
                .bind(case.env.lineage.project_id).bind(case.env.lineage.task_id).bind(project).bind(repository).bind(&primary_head).bind(access).execute(&case.env.env.pool).await.unwrap();
            install_inventory(
                &case,
                repository,
                &primary_head,
                vec![],
                (child && child_lfs) || writable_lfs_sibling,
            );
            if child {
                case.retain_fixture_child(project, repository, &primary_head)
                    .await;
                links.push(json!({"repository_id":repository,"binding_generation":1,"submodule_v1":{"parent_repository_id":primary,"parent_commit":primary_head,"modules_blob_oid":"d".repeat(40),"path":"deps/shared","gitlink_oid":primary_head}}));
                mapped.push(super::submodule_mappings::Child {
                    project,
                    repository,
                    path: "deps/shared".into(),
                    oid: primary_head.clone(),
                });
            }
        }
    }
    let descriptor =
        install_inventory(&case, primary, &primary_head, links, primary_lfs).unwrap_or(Value::Null);
    if !mapped.is_empty() {
        // The committed .gitmodules declares the gitlink; the owner maps it.
        let text = "[submodule \"shared\"]\n\tpath = deps/shared\n\turl = ../shared\n";
        let blob = super::submodule_mappings::blob(text.as_bytes());
        {
            let mut inventories = case.source_inventories.lock().unwrap();
            let parent = inventories
                .get_mut(&(primary, primary_head.clone()))
                .unwrap();
            parent["modules_v1"] = json!({"blob_oid":blob,"text":text});
            for link in parent["submodules"].as_array_mut().unwrap() {
                link["submodule_v1"]["modules_blob_oid"] = json!(blob);
            }
        }
        super::submodule_mappings::map_all(&case, &primary_head, &mapped).await;
    }
    (case, descriptor)
}

fn enroll(case: &mut Case, enrolled: bool) {
    Arc::make_mut(&mut case.env.env.state.config).delivery =
        Some(aq_delivery::github::DeliveryConfig {
            git_http_socket: Some(case.env.env._dir.path().join("unused-http.sock")),
            project_allowlist: if enrolled {
                std::collections::BTreeSet::from([case.env.lineage.project_id])
            } else {
                Default::default()
            },
            task_allowlist: (!enrolled).then(Default::default),
            ..Default::default()
        });
}

async fn feature_offer(case: &Case, required: bool) -> NativeOffer {
    // Advertise the existing supplemental-workspace transport independently of
    // feature capabilities. No feature-aware worker decoder is assumed here.
    let mut offered = None;
    for _ in 0..4 {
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
        if let Some(item) = body["body"]["offers"].as_array().unwrap().first() {
            assert_eq!(
                item["workspace_required"].as_bool().unwrap_or(false),
                required
            );
            let page =
                aq_profiled_state::git_author::decode_poll_reply(&bytes, &case.request).unwrap();
            offered = Some(page.offers[0].native.clone());
            break;
        }
        native_offer::assembled(case).await;
    }
    let offer = offered.expect("source inventory offer");
    assert!(
        !offer
            .offered
            .offer
            .required_capabilities
            .iter()
            .any(|c| c.id.as_str() == "lfs_v1")
    );
    offer
}
fn renewal_request(c: &Prepared, grant: &InitialGrantDelivery) -> Renew {
    Renew {
        schema_version: 1,
        operation_id: Uuid::new_v4(),
        identity: c.request.identity.clone(),
        binding: c.request.binding.clone(),
        grant_id: grant.original.grant.grant_id,
        reservation_id: c.request.reservation.reservation_id,
        guardian_id: c.request.guardian_id,
        launch_id: c.request.launch_id,
        journal_revision: c.request.journal_revision + 1,
    }
}
#[tokio::test]
async fn primary_only_large_manifest_prepares_renews_replays_and_survives_router_restart() {
    let (mut c, descriptor) = setup_feature_offer(false).await;
    let path = format!("/v1/git/grants/{}/workspaces", c.request.binding.attempt_id);
    let (status, bytes) = get(&c.case, &path).await;
    assert_eq!(status, 200, "{}", String::from_utf8_lossy(&bytes));
    let body: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(body["workspaces"], json!([]));
    assert_eq!(body["primary_lfs_v1"], descriptor);
    assert!(bytes.len() < 32768);
    let transfer = format!(
        "{path}/lfs/{}/{}",
        descriptor["repository_id"].as_str().unwrap(),
        descriptor["manifest_sha256"].as_str().unwrap()
    );
    let (status, manifest) = get(&c.case, &transfer).await;
    assert_eq!(status, 200);
    assert_eq!(
        Digest::of(&manifest).as_str(),
        descriptor["manifest_sha256"].as_str().unwrap()
    );
    let initial = grant(&c).await.unwrap();
    let request = renewal_request(&c, &initial);
    let renewed = renewal::renew(
        &c.case.env.env.state,
        &auth(&c).await,
        &request,
        Uuid::new_v4(),
    )
    .await
    .unwrap();
    let mut config = (*c.case.env.env.state.config).clone();
    // Reconstruct the daemon's startup registry and routers over durable rows.
    let registry = config
        .intelligence
        .as_ref()
        .unwrap()
        .config
        .clone()
        .load()
        .unwrap();
    crate::common::selection::replace_startup_registry(&mut config, registry);
    c.case.env.env.state.config = Arc::new(config);
    let replay = renewal::renew(
        &c.case.env.env.state,
        &auth(&c).await,
        &request,
        Uuid::new_v4(),
    )
    .await
    .unwrap();
    assert_eq!(renewed.versions, replay.versions);
    let (status, after) = get(&c.case, &path).await;
    assert_eq!(status, 200);
    assert_eq!(bytes, after);
    assert_eq!(get(&c.case, &transfer).await, (200, manifest));
    let digest = descriptor["manifest_sha256"].as_str().unwrap();
    c.case
        .lfs_manifests
        .lock()
        .unwrap()
        .get_mut(digest)
        .unwrap()
        .pop();
    assert!(grant(&c).await.is_err());
    assert!(
        renewal::renew(
            &c.case.env.env.state,
            &auth(&c).await,
            &request,
            Uuid::new_v4()
        )
        .await
        .is_err()
    );
    assert_eq!(get(&c.case, &transfer).await.0, 409);
}
#[tokio::test]
async fn incompatible_runtime_receives_no_partial_primary_or_workspace_grant() {
    let (c, _) = setup_feature_offer(false).await;
    let node = c.case.env.env.node;
    let pool = &c.case.env.env.pool;
    let raw: Value =
        sqlx::query_scalar("SELECT state->'native' FROM execution_nodes WHERE node_id=$1")
            .bind(node)
            .fetch_one(pool)
            .await
            .unwrap();
    let mut native: aq_server::profiled_execution::registration::NativeRegistration =
        serde_json::from_value(raw).unwrap();
    native
        .request
        .capabilities
        .retain(|cap| cap.id.as_str() != "lfs_v1");
    native.semantic_digest =
        aq_server::profiled_execution::registration::semantic_digest(&native.request).unwrap();
    let mut tx = pool.begin().await.unwrap();
    sqlx::query("SET LOCAL session_replication_role=replica")
        .execute(&mut *tx)
        .await
        .unwrap();
    sqlx::query("UPDATE execution_nodes SET state=jsonb_set(state,'{native}',$2) WHERE node_id=$1")
        .bind(node)
        .bind(json!(native))
        .execute(&mut *tx)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    for suffix in ["", "/workspaces"] {
        let (status, bytes) = get(
            &c.case,
            &format!("/v1/git/grants/{}{suffix}", c.request.binding.attempt_id),
        )
        .await;
        assert_eq!(status, 409, "{}", String::from_utf8_lossy(&bytes));
        let body: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(body["error"], "workspace_source_unavailable");
        let message = body["message"].as_str().unwrap();
        for expected in [
            "Workspace preparation requires lfs_v1 version 1 on the current qualified runtime and environment.",
            "Responsible: worker runtime and environment qualification.",
            "Next: register a worker",
            "AQ rechecks this task when worker capabilities change",
        ] {
            assert!(message.contains(expected), "{message}");
        }
    }
    assert!(grant(&c).await.is_err());
    ungranted(&c).await;
}
#[tokio::test]
async fn child_lfs_and_ordinary_read_only_source_preserve_source_permissions() {
    let (c, primary) = setup_feature_offer(true).await;
    let path = format!("/v1/git/grants/{}/workspaces", c.request.binding.attempt_id);
    let (status, bytes) = get(&c.case, &path).await;
    assert_eq!(status, 200, "{}", String::from_utf8_lossy(&bytes));
    let body: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(body["primary_lfs_v1"], primary);
    let sources = body["workspaces"].as_array().unwrap();
    assert_eq!(sources.len(), 2);
    assert!(sources.iter().any(|s| s["access"] == "read"));
    let child = sources
        .iter()
        .find(|s| s.get("submodule_v1").is_some())
        .unwrap();
    assert!(child.get("lfs_v1").is_some());
    assert_eq!(child["access"], "read");
    assert_eq!(child["checkout_head"], child["submodule_v1"]["gitlink_oid"]);
    assert!(
        sources
            .iter()
            .any(|s| s.get("lfs_v1").is_none() && s.get("submodule_v1").is_none())
    );
    // Altering the source permission invalidates the entire grant, not just
    // that source's extension.
    let id: Uuid = serde_json::from_value(child["project_id"].clone()).unwrap();
    sqlx::query("UPDATE task_workspace_sources SET access='write' WHERE target_project_id=$1")
        .bind(id)
        .execute(&c.case.env.env.pool)
        .await
        .unwrap();
    assert_eq!(get(&c.case, &path).await.0, 409);
}

#[tokio::test]
async fn sibling_features_also_require_capabilities_when_primary_uses_legacy_source_transfer() {
    let (c, _) = setup_feature_offer_with(true, false, false).await;
    let attempt = c.request.binding.attempt_id;
    let (status, bytes) = get(&c.case, &format!("/v1/git/grants/{attempt}/workspaces")).await;
    assert_eq!(status, 200, "{}", String::from_utf8_lossy(&bytes));
    let body: Value = serde_json::from_slice(&bytes).unwrap();
    assert!(body.get("primary_lfs_v1").is_none());
    assert!(
        body["workspaces"]
            .as_array()
            .unwrap()
            .iter()
            .any(|s| s.get("lfs_v1").is_some() && s.get("submodule_v1").is_some())
    );
    assert_eq!(
        get(&c.case, &format!("/v1/git/grants/{attempt}")).await.0,
        404
    );
    grant(&c).await.unwrap();
}

#[tokio::test]
async fn legacy_primary_source_transfer_carries_primary_lfs_without_siblings() {
    let (c, descriptor) = setup_feature_offer_with(false, true, false).await;
    let attempt = c.request.binding.attempt_id;
    let (status, bytes) = get(&c.case, &format!("/v1/git/grants/{attempt}/workspaces")).await;
    assert_eq!(status, 200, "{}", String::from_utf8_lossy(&bytes));
    let body: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(body["primary_lfs_v1"], descriptor);
    assert_eq!(body["workspaces"], json!([]));
    assert_eq!(
        get(&c.case, &format!("/v1/git/grants/{attempt}")).await.0,
        404
    );
    grant(&c).await.unwrap();
}

#[tokio::test]
async fn object_stream_checks_exact_membership_authority_and_integrity_on_every_read() {
    let (c, descriptor) = setup_feature_offer(false).await;
    let attempt = c.request.binding.attempt_id;
    let object = native_offer::lfs_fixture_bytes();
    let digest = Digest::of(&object);
    let repository = descriptor["repository_id"].as_str().unwrap();
    let head = descriptor["checkout_head"].as_str().unwrap();
    let route = |repository: &str, sha256: &str, generation: u64, head: &str, size: usize| {
        format!(
            "/v1/git/grants/{attempt}/workspaces/lfs/{repository}/{sha256}/object?binding_generation={generation}&checkout_head={head}&size={size}"
        )
    };
    let correct = route(repository, digest.as_str(), 1, head, object.len());
    let denied = [
        route(
            &Uuid::new_v4().to_string(),
            digest.as_str(),
            1,
            head,
            object.len(),
        ),
        route(repository, &"d".repeat(64), 1, head, object.len()),
        route(repository, digest.as_str(), 2, head, object.len()),
        route(
            repository,
            digest.as_str(),
            1,
            &"f".repeat(40),
            object.len(),
        ),
        route(repository, digest.as_str(), 1, head, object.len() + 1),
    ];
    for expected_reads in 0..=1 {
        for path in &denied {
            assert_eq!(get(&c.case, path).await.0, 403);
        }
        assert_eq!(
            c.case
                .lfs_peer
                .reads
                .load(std::sync::atomic::Ordering::SeqCst),
            expected_reads
        );
        let (status, bytes) = get(&c.case, &correct).await;
        assert_eq!(status, 200, "{}", String::from_utf8_lossy(&bytes));
        assert_eq!(bytes, object);
    }
    for fault in ["interrupted", "changed", "overlong"] {
        *c.case.lfs_peer.fault.lock().unwrap() = Some(fault);
        let response = request_object(&c.case, &correct).await;
        assert_eq!(response.status(), 200);
        assert!(response.headers().get("location").is_none());
        assert_eq!(response.headers()["aq-source-sha256"], digest.as_str());
        assert!(
            to_bytes(response.into_body(), 2_097_152).await.is_err(),
            "{fault}"
        );
    }
    *c.case.lfs_peer.fault.lock().unwrap() = None;
    assert_lapsed_and_revoked_reads_denied(&c, &correct).await;
}

#[tokio::test]
async fn lapsed_or_revoked_grant_cannot_open_a_cold_object_stream() {
    let (c, descriptor) = setup_feature_offer(false).await;
    let attempt = c.request.binding.attempt_id;
    let repository = descriptor["repository_id"].as_str().unwrap();
    let head = descriptor["checkout_head"].as_str().unwrap();
    let object = native_offer::lfs_fixture_bytes();
    let digest = Digest::of(&object);
    let size = object.len();
    let path = format!(
        "/v1/git/grants/{attempt}/workspaces/lfs/{repository}/{digest}/object?binding_generation=1&checkout_head={head}&size={size}",
        digest = digest.as_str(),
    );
    assert_lapsed_and_revoked_reads_denied(&c, &path).await;
}

async fn assert_lapsed_and_revoked_reads_denied(c: &Prepared, path: &str) {
    use std::sync::atomic::Ordering::SeqCst;

    let initial = grant(c).await.unwrap();
    let time = &c.clock;
    let reads = c.case.lfs_peer.reads.load(SeqCst);
    let previous = time.swap(initial.original.grant.expires_at_ms as i64, SeqCst);
    assert_eq!(get(&c.case, path).await.0, 403);
    time.store(previous, SeqCst);
    sqlx::query("UPDATE nodes SET revoked_at=now() WHERE id=$1")
        .bind(c.case.env.env.node)
        .execute(&c.case.env.env.pool)
        .await
        .unwrap();
    let status = get(&c.case, path).await.0;
    assert!(matches!(status, 401 | 403), "{status}");
    assert_eq!(c.case.lfs_peer.reads.load(SeqCst), reads);
}

#[tokio::test]
async fn missing_upstream_blocks_prepare_and_recheck_preserves_the_assignment() {
    let (c, descriptor) = setup_feature_offer(false).await;
    let object = Digest::of(&native_offer::lfs_fixture_bytes());
    for (fault, cause) in [
        ("missing", "missing from central storage and upstream"),
        ("corrupt", "content failed size or SHA-256 verification"),
        ("denied", "upstream access denied"),
    ] {
        *c.case.lfs_peer.fault.lock().unwrap() = Some(fault);
        let error = grant(&c).await.unwrap_err().to_api_error();
        assert_eq!(error.error, "workspace_source_unavailable");
        for expected in [
            descriptor["repository_id"].as_str().unwrap(),
            descriptor["checkout_head"].as_str().unwrap(),
            "design/asset 0.bin",
            object.as_str(),
            cause,
        ] {
            assert!(error.message.contains(expected), "{}", error.message);
        }
        ungranted(&c).await;
    }
    *c.case.lfs_peer.fault.lock().unwrap() = None;
    let initial = grant(&c).await.unwrap();
    assert_eq!(initial.original.grant.binding, c.request.binding);
    assert_eq!(
        grant(&c).await.unwrap().original.grant,
        initial.original.grant
    );
}

#[tokio::test]
async fn capacity_wait_counts_cached_objects_once_and_each_checkout_path() {
    let mut case = native_offer::setup_source_features().await;
    let repository = case.env.frozen.project.binding.repository_id;
    install_inventory(&case, repository, &"a".repeat(40), vec![], true);
    enroll(&mut case, true);
    case.request.available.disk_bytes = 2_097_152;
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
    assert_eq!(response.status(), 200);
    let body = to_bytes(response.into_body(), 2_097_152).await.unwrap();
    let page: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(page["body"]["offers"], json!([]));
    native_offer::assembled(&case).await;
    let reason: Value =
        sqlx::query_scalar("SELECT refusal FROM task_offer_refusals WHERE task_id=$1")
            .bind(case.env.lineage.task_id)
            .fetch_one(&case.env.env.pool)
            .await
            .unwrap();
    assert_eq!(reason["code"], "slot_resources_short");
    assert_eq!(reason["available"]["disk_bytes"], 2_097_152);
    let lfs_bytes = 401 * native_offer::lfs_fixture_bytes().len() as u64;
    let disk = reason["required"]["disk_bytes"].as_u64().unwrap();
    // The remainder is the existing Git bundle estimate.
    assert!(
        (lfs_bytes + 1..lfs_bytes + 1_048_576).contains(&disk),
        "{reason}"
    );
}

#[path = "source_inventories/disk_accounting.rs"]
mod disk_accounting;
#[path = "source_inventories/lfs_checkpoints.rs"]
mod lfs_checkpoints;
#[path = "source_inventories/lfs_exchange.rs"]
mod lfs_exchange;
#[path = "source_inventories/lfs_recovery.rs"]
mod lfs_recovery;
#[path = "source_inventories/returned_checkouts.rs"]
mod returned_checkouts;
#[path = "source_inventories/scheduler_matrix.rs"]
mod scheduler_matrix;

fn repository_path(case: &Case) -> std::path::PathBuf {
    case.env
        .env
        .state
        .source_retention
        .as_ref()
        .unwrap()
        .config
        .git_root
        .join("git-http-repositories")
        .join(case.env.frozen.project.binding.repository_id.to_string())
}

/// Serve the test's central repository over the fake Git HTTP socket and
/// configure the server's trusted receive-pack to use it.
async fn serve_git_http(
    case: &mut Case,
    repository: Uuid,
    base: &str,
) -> aq_delivery::git_grant::fake::FakeGitHttp {
    let root = repository_path(case);
    let dir = root.parent().unwrap().parent().unwrap().to_owned();
    let http =
        aq_delivery::git_grant::fake::FakeGitHttp::serve(&dir, repository, base.into()).await;
    let config = Arc::make_mut(&mut case.env.env.state.config);
    config.delivery.as_mut().unwrap().git_http_socket = Some(http.socket.clone());
    http
}

/// Every ref of the central repository and its commit.
fn refs(bare: &std::path::Path) -> std::collections::BTreeMap<String, String> {
    git(bare, &["for-each-ref", "--format=%(refname) %(objectname)"])
        .lines()
        .map(|line| {
            let (name, oid) = line.split_once(' ').unwrap();
            (name.to_owned(), oid.to_owned())
        })
        .collect()
}

/// The returned checkout used only registered aq-git operations, with the
/// exact lease and main head, and one scoped receive-pack of the task ref.
fn assert_returned_operations(
    case: &Case,
    http: &aq_delivery::git_grant::fake::FakeGitHttp,
    (task_ref, lease, main, merged): (&str, &str, &str, &str),
) {
    let sent = case.lfs_peer.return_operations.lock().unwrap().clone();
    let names: Vec<_> = sent
        .iter()
        .map(|r| r["operation"].as_str().unwrap())
        .collect();
    assert_eq!(
        names,
        [
            "candidate.create",
            "candidate.create",
            "artifact.import",
            "retention.release",
            "retention.release",
            "retention.release"
        ]
    );
    let registered: Value =
        serde_json::from_str(include_str!("../../../../../../vendor/git-candidate.json")).unwrap();
    let registered = registered["contract"]["operations"].as_array().unwrap();
    assert!(names.iter().all(|name| registered.contains(&json!(name))));
    let ids = aq_delivery::commands::ReturnOperations::new(
        &aq_delivery::commands::GitTarget {
            repository_id: case.env.frozen.project.binding.repository_id,
            binding_generation: 1,
        },
        task_ref,
        lease,
        main,
    );
    let oid = |hex: &str| json!({"algorithm":"sha1","hex":hex});
    assert_eq!(sent[0]["operation_id"], json!(ids.retain));
    assert_eq!(sent[0]["params"]["base"], oid(lease));
    assert_eq!(sent[1]["operation_id"], json!(ids.merge));
    assert_eq!(sent[1]["params"]["base"], oid(main));
    assert_eq!(
        sent[1]["params"]["sources"],
        json!([{"oid":oid(lease),"retention_handle":ids.retain}])
    );
    assert_eq!(sent[2]["operation_id"], json!(ids.import));
    assert_eq!(
        sent[2]["params"],
        json!({"artifact_handle":ids.incoming,"attempt_id":ids.scope,"base":oid(main),
            "source":oid(merged),"task_ref":task_ref})
    );
    let pushes: Vec<_> = http
        .seen
        .lock()
        .unwrap()
        .iter()
        .filter(|h| {
            h.get("content-type")
                .is_some_and(|v| v == "application/x-git-receive-pack-request")
        })
        .cloned()
        .collect();
    assert_eq!(pushes.len(), 1);
    let header = |name: &str| pushes[0][name].to_str().unwrap().to_owned();
    assert_eq!(header("aq-operation"), ids.import.to_string());
    assert_eq!(header("aq-attempt"), ids.scope.to_string());
    assert_eq!(header("aq-base"), main);
    assert_eq!(header("aq-task-ref"), task_ref);
    assert_eq!(header("aq-binding-generation"), "1");
}

#[tokio::test]
async fn returned_grant_replans_after_main_introduces_lfs_and_keeps_returned_work() {
    let mut case = native_offer::setup_source_features().await;
    let work = tempfile::tempdir().unwrap();
    let dir = work.path();
    git(dir, &["init", "-b", "main"]);
    git(
        dir,
        &["commit", "--allow-empty", "-m", "approved plain base"],
    );
    let base = git(dir, &["rev-parse", "HEAD"]);
    let task = case.env.lineage.task_id;
    let task_ref = aq_delivery::commands::task_branch(task);
    let task_branch = task_ref.trim_start_matches("refs/heads/");
    git(dir, &["switch", "-c", task_branch]);
    std::fs::write(dir.join("returned.txt"), "work from review\n").unwrap();
    git(dir, &["add", "returned.txt"]);
    git(dir, &["commit", "-m", "returned work"]);
    let retained = git(dir, &["rev-parse", "HEAD"]);
    git(dir, &["switch", "main"]);
    std::fs::create_dir(dir.join("design")).unwrap();
    std::fs::write(
        dir.join("design/.gitattributes"),
        "*.bin filter=lfs diff=lfs merge=lfs -text\n",
    )
    .unwrap();
    let asset = native_offer::lfs_fixture_bytes();
    // The fixture writes the pointer directly. The shared Git helper ignores
    // runner LFS filters so the merge can use that pointer without downloading.
    std::fs::write(
        dir.join("design/brand logo.bin"),
        format!(
            "version https://git-lfs.github.com/spec/v1\noid sha256:{}\nsize {}\n",
            Digest::of(&asset).as_str(),
            asset.len()
        ),
    )
    .unwrap();
    git(dir, &["add", "design"]);
    git(dir, &["commit", "-m", "main adds LFS"]);
    let upstream = git(dir, &["rev-parse", "HEAD"]);
    git(dir, &["switch", "-c", "fixture-merge", &retained]);
    git(
        dir,
        &[
            "merge",
            "--no-ff",
            "-m",
            "merge LFS into retained work",
            &upstream,
        ],
    );
    let merged = git(dir, &["rev-parse", "HEAD"]);
    let bare = repository_path(&case);
    std::fs::create_dir_all(bare.parent().unwrap()).unwrap();
    git(dir, &["clone", "--bare", ".", bare.to_str().unwrap()]);
    git(&bare, &["update-ref", "refs/heads/main", &base]);
    case.pin_source(base.clone()).await;
    enroll(&mut case, true);
    let repository = case.env.frozen.project.binding.repository_id;
    // The trusted receive-pack reaches the same central repository.
    let http = serve_git_http(&mut case, repository, &base).await;
    for head in [&base, &retained] {
        install_inventory(&case, repository, head, vec![], false);
    }
    install_inventory(&case, repository, &upstream, vec![], true);
    let descriptor = install_inventory(&case, repository, &merged, vec![], true).unwrap();
    // Only the lease that lacks main merges; a lease containing main is its
    // own checkout, so the peer is never asked to merge it again.
    case.lfs_peer
        .return_heads
        .lock()
        .unwrap()
        .insert((retained.clone(), upstream.clone()), merged.clone());
    sqlx::query("INSERT INTO delivery_decisions(result_id,task_id,decision,reason,decided_at_ms,update_from_main)
                 VALUES ($1,$2,'returned','merge_conflict',1,true)")
        .bind(Uuid::new_v4()).bind(task).execute(&case.env.env.pool).await.unwrap();
    let stale = feature_offer(&case, false).await;
    // The lease already contains that main: a no-op return merges nothing
    // and moves no ref.
    assert!(case.lfs_peer.return_operations.lock().unwrap().is_empty());
    let original = stale.offered.offer.binding.attempt_id;
    let orig_clock = case.env.env.state.clock.clone();
    let c = setup_from(case, stale).await;
    git(&bare, &["update-ref", "refs/heads/main", &upstream]);
    let err = grant(&c).await.unwrap_err().to_api_error();
    assert_eq!(err.error, "workspace_source_unavailable");
    ungranted(&c).await;
    assert_eq!(git(&bare, &["rev-parse", &task_ref]), retained);
    let refs_before = refs(&bare);

    // Exercise the existing expiry and release path for the stale preparation.
    let now = c
        .clock
        .fetch_add(30_000, std::sync::atomic::Ordering::SeqCst);
    aq_server::profiled_execution::no_grant::close_expired(
        &c.case.env.env.state,
        c.case.env.env.node,
        original,
    )
    .await
    .unwrap()
    .unwrap();
    let mut case = c.case;
    case.env.env.state.clock = orig_clock;
    let mut tx = case.env.env.pool.begin().await.unwrap();
    sqlx::query("SET LOCAL session_replication_role=replica")
        .execute(&mut *tx)
        .await
        .unwrap();
    sqlx::query(
        "UPDATE profiled_never_granted_closures SET closed_at_ms=$2-30000 WHERE attempt_id=$1",
    )
    .bind(original)
    .bind(now)
    .execute(&mut *tx)
    .await
    .unwrap();
    tx.commit().await.unwrap();
    let renewed = feature_offer(&case, true).await;
    let c = setup_from(case, renewed).await;
    let attempt = c.request.binding.attempt_id;
    assert_ne!(attempt, original);
    let (status, bytes) = get(&c.case, &format!("/v1/git/grants/{attempt}/workspaces")).await;
    let supplemental: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(status, 200, "{supplemental}");
    assert_eq!(supplemental["primary_lfs_v1"], descriptor);
    assert_eq!(git(&bare, &["rev-parse", &task_ref]), merged);
    assert_eq!(
        git(&bare, &["show", &format!("{merged}:returned.txt")]),
        "work from review"
    );
    // Only the granted task ref moved, from the exact lease to the merge.
    let mut expected = refs_before;
    expected.insert(task_ref.clone(), merged.clone());
    assert_eq!(refs(&bare), expected);
    assert_returned_operations(&c.case, &http, (&task_ref, &retained, &upstream, &merged));
    let prepared = grant(&c).await.unwrap();
    assert_eq!(
        grant(&c).await.unwrap().original.grant.grant_id,
        prepared.original.grant.grant_id
    );

    let source = format!("/v1/git/grants/{attempt}/workspaces/lfs/{repository}");
    let manifest_sha256 = descriptor["manifest_sha256"].as_str().unwrap();
    let manifest = format!("{source}/{manifest_sha256}");
    let object_sha256 = Digest::of(&asset);
    let object = format!(
        "{source}/{}/object?binding_generation=1&checkout_head={merged}&size={}",
        object_sha256.as_str(),
        asset.len()
    );
    let update_main = |head| git(&bare, &["update-ref", "refs/heads/main", head]);
    for expected_reads in 0..=1 {
        update_main(&merged);
        for path in [&manifest, &object] {
            let (status, body) = get(&c.case, path).await;
            assert_eq!(status, 409, "{}", String::from_utf8_lossy(&body));
            let refusal: Value = serde_json::from_slice(&body).unwrap();
            assert_eq!(refusal["error"], "workspace_source_unavailable");
        }
        assert_eq!(
            c.case
                .lfs_peer
                .reads
                .load(std::sync::atomic::Ordering::SeqCst),
            expected_reads
        );
        if expected_reads == 0 {
            update_main(&upstream);
            let (status, bytes) = get(&c.case, &manifest).await;
            assert_eq!(status, 200);
            assert_eq!(Digest::of(&bytes).as_str(), manifest_sha256);
            let (status, bytes) = get(&c.case, &object).await;
            assert_eq!(status, 200);
            assert_eq!(bytes, asset);
        }
    }

    update_main(&upstream);
    let response = request_object(&c.case, &object).await;
    assert_eq!(response.status(), 200);
    let mut body = response.into_body().into_data_stream();
    let first = body.next().await.unwrap().unwrap();
    assert!(!first.is_empty() && first.len() < asset.len());
    update_main(&merged);
    let mut received = first.len();
    loop {
        match body.next().await {
            Some(Ok(chunk)) => received += chunk.len(),
            Some(Err(error)) => {
                assert_eq!(error.to_string(), "workspace source authority changed");
                break;
            }
            None => panic!("stale return stream completed"),
        }
    }
    assert!(received < asset.len());
}

#[tokio::test]
async fn checkpoint_exchanges_only_missing_objects_and_commits_verified_bytes() {
    let mut case = native_offer::setup_source_features().await;
    let fixture = tempfile::tempdir().unwrap();
    git(fixture.path(), &["init", "-b", "main"]);
    git(fixture.path(), &["commit", "--allow-empty", "-m", "base"]);
    let base = git(fixture.path(), &["rev-parse", "HEAD"]);
    let bare = repository_path(&case);
    std::fs::create_dir_all(bare.parent().unwrap()).unwrap();
    git(
        fixture.path(),
        &["clone", "--bare", ".", bare.to_str().unwrap()],
    );
    case.pin_source(base).await;
    let repository = case.env.frozen.project.binding.repository_id;
    let base = git(&bare, &["rev-parse", "HEAD"]);
    let descriptor = install_inventory(&case, repository, &base, vec![], true).unwrap();
    enroll(&mut case, true);
    let offer = feature_offer(&case, true).await;
    let c = setup_from(case, offer).await;
    grant(&c).await.unwrap();
    let case = &c.case;
    let attempt = c.request.binding.attempt_id;
    let repository = descriptor["repository_id"].as_str().unwrap();
    let base = descriptor["checkout_head"].as_str().unwrap();
    // The candidate tracks the asset; the peer derives the range from Git.
    std::fs::create_dir_all(fixture.path().join("design")).unwrap();
    std::fs::write(
        fixture.path().join("design/.gitattributes"),
        "*.bin filter=lfs diff=lfs merge=lfs -text\n",
    )
    .unwrap();
    std::fs::write(
        fixture.path().join("design/brand logo.bin"),
        native_offer::lfs_pointer(&native_offer::lfs_fixture_bytes()),
    )
    .unwrap();
    git(fixture.path(), &["add", "-A"]);
    git(fixture.path(), &["commit", "-m", "candidate"]);
    let head = git(fixture.path(), &["rev-parse", "HEAD"]);
    let task_ref = aq_delivery::commands::task_branch(case.env.lineage.task_id);
    git(
        fixture.path(),
        &["push", bare.to_str().unwrap(), &format!("HEAD:{task_ref}")],
    );
    let operation = Uuid::new_v4();
    let route = format!("/v1/git/grants/{attempt}/workspaces/lfs/{repository}/checkpoint");
    let range = json!({"operation_id":operation,"binding_generation":1,"base":base,"head":head});
    let request = |method, path: &str, body: Vec<u8>| {
        aq_server::build_worker_router(case.env.env.state.clone()).oneshot(
            Request::builder()
                .method(method)
                .uri(path)
                .header(
                    "authorization",
                    format!("Bearer {}", case.env.env.credential),
                )
                .header("content-type", "application/json")
                .body(Body::from(body))
                .unwrap(),
        )
    };
    let object = native_offer::lfs_fixture_bytes();
    let sha256 = Digest::of(&object);
    let expected = json!({"sha256":sha256,"size":object.len()});
    let response = request("POST", &route, serde_json::to_vec(&range).unwrap())
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let data = to_bytes(response.into_body(), 4096).await.unwrap();
    assert_eq!(
        serde_json::from_slice::<Value>(&data).unwrap(),
        json!({"missing":[expected]})
    );
    let put = format!(
        "{route}/{}?operation_id={operation}&binding_generation=1&base={base}&head={head}&size={}",
        sha256.as_str(),
        object.len()
    );
    let invalid = request("PUT", &put, object[..object.len() - 1].to_vec())
        .await
        .unwrap();
    assert_eq!(invalid.status(), 400);
    assert!(case.lfs_peer.checkpoint_uploads.lock().unwrap().is_empty());
    let response = request("PUT", &put, object).await.unwrap();
    assert_eq!(response.status(), 200);
    let data = to_bytes(response.into_body(), 4096).await.unwrap();
    assert_eq!(serde_json::from_slice::<Value>(&data).unwrap(), expected);
    assert_eq!(
        *case.lfs_peer.checkpoint_uploads.lock().unwrap(),
        [operation]
    );
    let response = request("POST", &route, serde_json::to_vec(&range).unwrap())
        .await
        .unwrap();
    let data = to_bytes(response.into_body(), 4096).await.unwrap();
    assert_eq!(
        serde_json::from_slice::<Value>(&data).unwrap(),
        json!({"missing":[]})
    );
}
