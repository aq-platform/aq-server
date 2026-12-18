//! Recorded peer doubles exercise the actual publication, preparation, renewal
//! and authenticated transfer routes. Real worker decoding is a separate owner.
use crate::common::native_offer::{self, Case};
use aq_admission::transport::Renew;
use aq_admission::{
    Digest, control::InitialGrantDelivery, startup::NativeOffer, transport::Prepare,
};
use aq_server::profiled_execution::renewal;
use aq_server::{
    profiled_execution::initial_grant,
    worker_api::{self, AuthenticatedNode},
};
use axum::{
    body::{Body, to_bytes},
    http::Request,
};
use serde_json::{Value, json};
use std::sync::Arc;
use tower::ServiceExt;
use uuid::Uuid;

pub(super) struct Prepared {
    pub(super) case: Case,
    pub(super) request: Prepare,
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
    let (_, _, request, _) = native_offer::prepare_request(&mut case, &offer).await;
    Prepared { case, request }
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
    (
        response.status().as_u16(),
        to_bytes(response.into_body(), 2_097_152)
            .await
            .unwrap()
            .to_vec(),
    )
}
fn install_inventory(
    case: &Case,
    repository: Uuid,
    head: &str,
    children: Vec<Value>,
    lfs: bool,
) -> Option<Value> {
    let descriptor = if lfs {
        let entries:Vec<_>=(0..400).map(|i|json!({"path":format!("design/asset {i}.bin"),"mode":"100644","blob_oid":"b".repeat(40),"sha256":"c".repeat(64),"size":1048576})).collect();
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
    let mut case = native_offer::setup_source_features().await;
    let primary = case.env.frozen.project.binding.repository_id;
    let primary_head = "a".repeat(40);
    let mut links = Vec::new();
    let mut mapped = Vec::new();
    if children {
        // Distinct disposable projects/repositories; ordinary read-only source
        // remains a sibling view beside the direct registered child.
        for child in [true, false] {
            // The direct child is a registered project whose binding shares
            // read access with the parent; its path is mapped below.
            let (project, repository) = if child {
                super::submodule_mappings::register_child(&case, true).await
            } else {
                let (project, repository) = (Uuid::new_v4(), Uuid::new_v4());
                sqlx::query("INSERT INTO project_execution_bindings(project_id,revision,binding,validated_at_ms,binding_observation) VALUES($1,1,jsonb_build_object('enabled',true,'repository_id',$2::text,'repository_binding_generation',1),1,'{}')")
                    .bind(project).bind(repository.to_string()).execute(&case.env.env.pool).await.unwrap();
                (project, repository)
            };
            sqlx::query("INSERT INTO task_workspace_sources(home_project_id,task_id,target_project_id,project_revision,repository_id,binding_generation,commit_oid,access,state) VALUES($1,$2,$3,1,$4,1,$5,$6,'approved')")
                .bind(case.env.lineage.project_id).bind(case.env.lineage.task_id).bind(project).bind(repository).bind(&primary_head).bind(if child { "write" } else { "read" }).execute(&case.env.env.pool).await.unwrap();
            install_inventory(&case, repository, &primary_head, vec![], child);
            if child {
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
            assert_eq!(item["workspace_required"], true);
            let page =
                aq_profiled_state::git_author::decode_poll_reply(&bytes, &case.request).unwrap();
            offered = Some(page.offers[0].native.clone());
            break;
        }
        native_offer::assembled(&case).await;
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
    let c = setup_from(case, offer).await;
    (c, descriptor)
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
        assert_eq!(
            body,
            json!({"error":"conflict","message":"workspace source feature unsupported"})
        );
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
    assert_eq!(child["access"], "write");
    assert_eq!(child["checkout_head"], child["submodule_v1"]["gitlink_oid"]);
    assert!(
        sources
            .iter()
            .any(|s| s.get("lfs_v1").is_none() && s.get("submodule_v1").is_none())
    );
    // Altering the source permission invalidates the entire grant, not just
    // that source's extension.
    let id: Uuid = serde_json::from_value(child["project_id"].clone()).unwrap();
    sqlx::query("UPDATE task_workspace_sources SET access='read' WHERE target_project_id=$1")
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
