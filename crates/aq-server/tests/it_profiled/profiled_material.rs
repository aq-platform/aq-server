//! Real SQL/router fences with explicitly synthetic provider material and runtime.
use crate::common;
use aq_admission::{Digest, Label, MaterialLease, transport::*};
use aq_selection::{AuthorizedCredential, BackendKind, CredentialKind, DeliveryCapability};
use aq_server::{
    execution::{
        authority::hot::{HotState, LaunchOwner},
        profiled::Status,
    },
    intelligence::config::{CredentialConfig, IntelligenceConfig, MaterialDeliveryMode},
    profiled_execution::{
        config::{ProfiledConfig, QualifiedRuntime},
        login_refresh::{
            self,
            api::{self, MaterialRefresh, RefreshOutcome},
        },
        material, material_api,
        registration::{self, NativeRegistration},
    },
};
use axum::{
    Router,
    body::Body,
    http::{Request, StatusCode},
};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use common::profiled::{Fixture, NOW, artifact, fixture, insert};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use std::{
    os::unix::fs::PermissionsExt,
    sync::{Arc, atomic::Ordering},
    time::Duration,
};
use tower::ServiceExt;
use uuid::Uuid;
const SECRET: &[u8] = b"synthetic-private-provider-material";
struct Case {
    f: Fixture,
    request: MaterialFetch,
    path: std::path::PathBuf,
    _dir: tempfile::TempDir,
}
async fn post(
    app: Router,
    path: &str,
    value: Value,
    credential: Option<&str>,
) -> axum::response::Response {
    let mut req = Request::post(path).header("content-type", "application/json");
    if let Some(credential) = credential {
        req = req.header("authorization", format!("Bearer {credential}"));
    } else {
        req = req
            .header("x-aq-dev-email", "owner@localhost")
            .header("x-aq-request", "1");
    }
    app.oneshot(
        req.body(Body::from(serde_json::to_vec(&value).unwrap()))
            .unwrap(),
    )
    .await
    .unwrap()
}
fn material_intelligence(f: &Fixture, path: &std::path::Path) -> IntelligenceConfig {
    let choice = &f.selection.choice;
    IntelligenceConfig {
        accounting: Default::default(),
        material_store: None,
        revision: 1,
        credentials: vec![CredentialConfig {
            kind: Default::default(),
            allowed_backends: aq_selection::default_allowed_backends(),
            credential: AuthorizedCredential {
                kind: Default::default(),
                profile: choice.credential_profile.clone(),
                provider: choice.provider.clone(),
                account_reference: choice.account_reference.clone(),
                endpoint_reference: choice.endpoint_reference.clone(),
                revision: f.selection.credential_revision,
                enabled: true,
                provisionable: false,
                material_owner: None,
                allowed_backends: aq_selection::default_allowed_backends(),
            },
            allowed_node_ids: vec![f.node.node_id],
            allow_enrolled_nodes: false,
            secret_file: Some(path.to_path_buf()),
            delivery_mode: Some(MaterialDeliveryMode::ServerMaterialV1),
            local_endpoint: false,
        }],
        qualified_harnesses: vec![],
    }
}

async fn setup() -> Case {
    let mut f = fixture().await;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("provider");
    std::fs::write(&path, SECRET).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
    let intelligence = material_intelligence(&f, &path);
    configure_material_delivery(&mut f, intelligence).await;
    let request = prepare(&f).await;
    Case {
        f,
        request,
        path,
        _dir: dir,
    }
}
async fn configure_material_delivery(f: &mut Fixture, intelligence: IntelligenceConfig) {
    let mut cfg = (*f.state.config).clone();
    cfg.intelligence = Some(Arc::new(intelligence.load().unwrap()));
    let registration = Register {
        schema_version: 1,
        operation_id: Uuid::new_v4(),
        identity: WorkerIdentity {
            node_id: f.node.node_id,
            boot_id: f.node.boot_id,
        },
        runtime: artifact("synthetic-runtime", b"code"),
        capabilities: vec![],
        features: vec![Feature::ServerMaterialV1],
    };
    let qualification = artifact("synthetic-qualification", b"qualified-synthetic-runtime");
    cfg.profiled_execution = Some(Arc::new(ProfiledConfig {
        definition_bodies: vec![],
        revision: 1,
        qualified_runtimes: vec![QualifiedRuntime {
            backend_kind: None,
            runtime: registration.runtime.clone(),
            qualification: qualification.clone(),
            capabilities: vec![],
            features: registration.features.clone(),
            material_delivery: Some(DeliveryCapability {
                adapter: artifact("synthetic-material-adapter", b"code"),
                version: 1,
            }),
        }],
        projects: vec![],
    }));
    f.state.config = Arc::new(cfg);
    aq_server::profiled_execution::policies::install(&f.state)
        .await
        .unwrap();
    let native = NativeRegistration {
        schema_version: 1,
        semantic_digest: registration::semantic_digest(&registration).unwrap(),
        request: registration,
        qualification,
        configuration_revision: 1,
        registered_at_ms: NOW,
    };
    let pool = f.db.pool().await;
    sqlx::query("UPDATE execution_nodes SET state=jsonb_set(state,'{native}',$2) WHERE node_id=$1")
        .bind(f.node.node_id)
        .bind(json!(native))
        .execute(&pool)
        .await
        .unwrap();
    let installed = post(
        aq_server::build_admin_router(f.state.clone()),
        "/api/intelligence/register",
        json!({}),
        None,
    )
    .await;
    assert_eq!(installed.status(), StatusCode::OK);
}

async fn prepare(f: &Fixture) -> MaterialFetch {
    let lease = MaterialLease {
        schema_version: 1,
        lease_id: Uuid::new_v4(),
        binding: f.profiled.offer.binding.clone(),
        credential_profile: f.selection.choice.credential_profile.clone(),
        credential_revision: f.selection.credential_revision,
        provider: Label::new(&f.selection.choice.provider).unwrap(),
        account_reference: Label::new(&f.selection.choice.account_reference).unwrap(),
        endpoint_reference: Label::new(&f.selection.choice.endpoint_reference).unwrap(),
        purpose: Label::new("model-authentication").unwrap(),
        material_digest: Digest::of(SECRET),
        material_bytes: SECRET.len() as u64,
        issued_at_ms: NOW,
        expires_at_ms: NOW + 1000,
    };
    prepare_with(f, lease).await
}

async fn prepare_with(f: &Fixture, lease: MaterialLease) -> MaterialFetch {
    let pool = f.db.pool().await;
    let attempt = insert(f).await;
    let owner = LaunchOwner {
        guardian_id: Uuid::new_v4(),
        launch_id: Uuid::new_v4(),
        reservation_id: Uuid::new_v4(),
    };
    let op = Uuid::new_v4();
    let plan = PreparationPlan {
        schema_version: 1,
        operation_id: op,
        binding: lease.binding.clone(),
        reservation: NoLaunchReservation {
            reservation_id: owner.reservation_id,
            reservation_operation_id: Uuid::new_v4(),
            reservation_journal_digest: Digest::of(b"synthetic-reservation"),
        },
        guardian_id: owner.guardian_id,
        launch_id: owner.launch_id,
        clock: DeliveryClock::new(NOW, NOW + 1000).unwrap(),
        materials: vec![lease.clone()],
    };
    let doc = TransportDocument::PreparationPlan(plan);
    doc.validate().unwrap();
    let mut tx = pool.begin().await.unwrap();
    sqlx::query("SELECT id FROM nodes WHERE id=$1 FOR UPDATE")
        .bind(f.node.node_id)
        .execute(&mut *tx)
        .await
        .unwrap();
    sqlx::query("SELECT attempt_id FROM execution_attempts WHERE attempt_id=$1 FOR UPDATE")
        .bind(attempt)
        .execute(&mut *tx)
        .await
        .unwrap();
    let mut hot = HotState::from_compat(&f.profiled).unwrap();
    sqlx::query("INSERT INTO profiled_authority_hot(attempt_id,state,record_revision,authority_revision,grant_revision) VALUES($1,$2,1,1,0)").bind(attempt).bind(json!(hot)).execute(&mut *tx).await.unwrap();
    hot.status = Status::Preparing;
    hot.owner = Some(owner);
    hot.preparation_operation_id = Some(op);
    sqlx::query("INSERT INTO profiled_execution_receipts(node_id,operation_id,kind,request_digest,response) VALUES($1,$2,'accept',$3,$4)").bind(f.node.node_id).bind(op).bind(Digest::of(b"synthetic-accept").as_str()).bind(json!(doc)).execute(&mut *tx).await.unwrap();
    sqlx::query("UPDATE profiled_authority_hot SET state=$2 WHERE attempt_id=$1")
        .bind(attempt)
        .bind(json!(hot))
        .execute(&mut *tx)
        .await
        .unwrap();
    let identity = format!(
        "{}@{}",
        lease.credential_profile.id.as_str(),
        lease.credential_profile.version.as_str()
    );
    sqlx::query("INSERT INTO admission_material_leases(lease_id,operation_id,request_digest,node_id,boot_id,prospective_attempt_id,admitted_attempt_id,offer_id,credential_identity,credential_revision,purpose,lease,verifier,state,issued_at_ms,expires_at_ms) VALUES($1,$2,$3,$4,$5,$6,$6,$7,$8,$9,$10,$11,$12,'admitted',$13,$14)").bind(lease.lease_id).bind(Uuid::new_v4()).bind(Digest::of(b"synthetic-material-issuance").as_str()).bind(f.node.node_id).bind(f.node.boot_id).bind(attempt).bind(lease.binding.offer_id).bind(identity).bind(lease.credential_revision as i64).bind(lease.purpose.as_str()).bind(json!(lease)).bind(Digest::of(lease.lease_id.as_bytes()).as_str()).bind(NOW as i64).bind((NOW+1000)as i64).execute(&mut *tx).await.unwrap();
    sqlx::query("INSERT INTO profiled_launch_materials(attempt_id,lease_id) VALUES($1,$2)")
        .bind(attempt)
        .bind(lease.lease_id)
        .execute(&mut *tx)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    MaterialFetch {
        schema_version: 1,
        operation_id: Uuid::new_v4(),
        identity: WorkerIdentity {
            node_id: f.node.node_id,
            boot_id: f.node.boot_id,
        },
        binding: lease.binding,
        lease_id: lease.lease_id,
    }
}
async fn fetch(c: &Case) -> axum::response::Response {
    post(
        aq_server::build_worker_router(c.f.state.clone()),
        "/v1/worker/profiled/material",
        json!(c.request),
        Some(&c.f.credential),
    )
    .await
}

fn opencode_login(account: &str, expires: u64) -> Vec<u8> {
    serde_json::to_vec(&json!({"openai": {
        "type": "oauth", "access": "fixture-access", "refresh": "fixture-refresh",
        "accountId": account, "expires": expires,
    }}))
    .unwrap()
}

fn issue_opencode(f: &Fixture, head: Option<&login_refresh::HeadSource>) -> MaterialLease {
    material::issue_for_selection_from(
        f.state.config.intelligence.as_ref().unwrap(),
        &f.selection,
        &f.profiled.offer.binding,
        Uuid::new_v4(),
        NOW,
        NOW + 1000,
        Some(BackendKind::DockerLocal),
        head,
    )
    .unwrap()
}

async fn opencode_case(
    provider: &str,
    kind: CredentialKind,
    bytes: &[u8],
) -> (Case, MaterialLease) {
    let mut f = fixture().await;
    f.selection.choice.provider = provider.into();
    f.selection.choice.harness = "opencode".into();
    f.selection.choice.cli_version = aq_selection::harness_catalog::OPENCODE_VERSION.into();
    f.selection.choice.adapter =
        artifact(aq_selection::harness_catalog::OPENCODE_ADAPTER, b"fixture");
    f.profiled = common::profiled::state_from_selection(&f.selection, &f.node);
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("auth.json");
    std::fs::write(&path, bytes).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
    let mut intelligence = material_intelligence(&f, &path);
    intelligence.material_store = Some(dir.path().join("store"));
    intelligence.credentials[0].kind = kind;
    configure_material_delivery(&mut f, intelligence).await;
    let lease = issue_opencode(&f, None);
    let request = prepare_with(&f, lease.clone()).await;
    (
        Case {
            f,
            request,
            path,
            _dir: dir,
        },
        lease,
    )
}

async fn write_back_opencode(c: &Case, base_version: i64, bytes: &[u8]) -> (StatusCode, Vec<u8>) {
    let request = MaterialRefresh {
        schema_version: 1,
        operation_id: Uuid::new_v4(),
        identity: c.request.identity.clone(),
        binding: c.request.binding.clone(),
        lease_id: c.request.lease_id,
        base_version,
        content_digest: Digest::of(bytes),
    };
    let response = aq_server::build_worker_router(c.f.state.clone())
        .oneshot(
            Request::post(api::PATH)
                .header("content-type", "application/octet-stream")
                .header("authorization", format!("Bearer {}", c.f.credential))
                .header(
                    api::HEADER,
                    URL_SAFE_NO_PAD.encode(serde_json::to_vec(&request).unwrap()),
                )
                .body(Body::from(bytes.to_vec()))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status();
    (
        status,
        response
            .into_body()
            .collect()
            .await
            .unwrap()
            .to_bytes()
            .to_vec(),
    )
}

async fn assert_opencode_delivery(c: &Case, version: &str, expected: &[u8]) {
    let response = fetch(c).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response.headers()["content-type"],
        "application/octet-stream"
    );
    assert_eq!(response.headers()[material_api::VERSION_HEADER], version);
    let metadata = response.headers()[material_api::METADATA_HEADER].as_bytes();
    let metadata: MaterialDelivery =
        serde_json::from_slice(&URL_SAFE_NO_PAD.decode(metadata).unwrap()).unwrap();
    assert_eq!(metadata.lease.lease_id, c.request.lease_id);
    assert_eq!(metadata.lease.schema_version, 1);
    assert_eq!(metadata.lease.provider.as_str(), "openai");
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    assert!(
        bytes.as_ref() == expected,
        "raw synthetic OpenCode login bytes"
    );
    metadata
        .lease
        .verify_material(&c.request.binding, &bytes, NOW)
        .unwrap();
}

#[tokio::test]
async fn opencode_ollama_installs_the_empty_endpoint_store_without_login_or_writeback() {
    let mut f = fixture().await;
    f.selection.choice.provider = "ollama".into();
    f.selection.choice.model = "qwen3.5:9b".into();
    f.selection.choice.harness = "opencode".into();
    f.selection.choice.cli_version = aq_selection::harness_catalog::OPENCODE_VERSION.into();
    f.selection.choice.adapter =
        artifact(aq_selection::harness_catalog::OPENCODE_ADAPTER, b"fixture");
    f.selection.choice.credential_profile = artifact(
        "aq.provider-record/00000000-0000-0000-0000-000000000007",
        b"endpoint",
    );
    f.profiled = common::profiled::state_from_selection(&f.selection, &f.node);
    assert!(f.profiled.offer.manifest.credentials.is_empty());
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("no-login");
    let mut intelligence = material_intelligence(&f, &path);
    let cfg = &mut intelligence.credentials[0];
    cfg.local_endpoint = true;
    cfg.secret_file = None;
    cfg.delivery_mode = None;
    configure_material_delivery(&mut f, intelligence).await;
    let lease = issue_opencode(&f, None);
    lease
        .validate_prepared_offer(&f.profiled.offer, NOW)
        .unwrap();
    let request = prepare_with(&f, lease.clone()).await;
    let c = Case {
        f,
        request,
        path,
        _dir: dir,
    };
    let response = fetch(&c).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert!(
        response
            .headers()
            .get(material_api::VERSION_HEADER)
            .is_none()
    );
    let body = response.into_body().collect().await.unwrap().to_bytes();
    assert_eq!(&body[..], b"{}");
    let registry = c.f.state.config.intelligence.as_ref().unwrap();
    let pool = c.f.db.pool().await;
    let mut tx = pool.begin().await.unwrap();
    assert!(
        login_refresh::continuous_locked(&mut tx, registry, 0, &lease)
            .await
            .unwrap()
    );
    let mut changed = lease;
    changed.material_digest = Digest::of(b"xx");
    assert!(
        !login_refresh::continuous_locked(&mut tx, registry, 0, &changed)
            .await
            .unwrap()
    );
    tx.rollback().await.unwrap();
    assert_eq!(
        write_back_opencode(&c, 0, &opencode_login("fixture", NOW + 20000))
            .await
            .0,
        StatusCode::CONFLICT
    );
    assert!(!c.path.exists());
}

#[tokio::test]
async fn opencode_chatgpt_auth_fetch_refresh_and_renewal_are_versioned() {
    let base = opencode_login("fixture-account", NOW + 10_000);
    let renewed = opencode_login("fixture-account", NOW + 20_000);
    let (mut c, lease) = opencode_case("openai", CredentialKind::SubscriptionLogin, &base).await;
    assert_opencode_delivery(&c, "0", &base).await;

    for rejected in [
        base.clone(),
        opencode_login("fixture-account", NOW + 9_000),
        opencode_login("different-account", NOW + 20_000),
    ] {
        let (status, body) = write_back_opencode(&c, 0, &rejected).await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert!(serde_json::from_slice::<RefreshOutcome>(&body).is_err());
    }
    for replayed in [false, true] {
        let (status, body) = write_back_opencode(&c, 0, &renewed).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            serde_json::from_slice::<RefreshOutcome>(&body).unwrap(),
            RefreshOutcome {
                accepted: true,
                version: 1,
                replayed
            }
        );
    }
    let stale = opencode_login("fixture-account", NOW + 30_000);
    let (status, body) = write_back_opencode(&c, 0, &stale).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(
        serde_json::from_slice::<RefreshOutcome>(&body).unwrap(),
        RefreshOutcome {
            accepted: false,
            version: 1,
            replayed: false
        }
    );

    let pool = c.f.db.pool().await;
    let registry = c.f.state.config.intelligence.clone().unwrap();
    let mut tx = pool.begin().await.unwrap();
    assert!(
        login_refresh::continuous_locked(&mut tx, &registry, 0, &lease)
            .await
            .unwrap()
    );
    tx.commit().await.unwrap();
    assert_eq!(
        sqlx::query_scalar::<_, i64>(
            "SELECT count(*) FROM profiled_launch_materials WHERE attempt_id=$1"
        )
        .bind(lease.binding.attempt_id)
        .fetch_one(&pool)
        .await
        .unwrap(),
        1
    );
    let head = login_refresh::newest_source(
        &pool,
        &registry,
        &lease.credential_profile,
        lease.credential_revision,
    )
    .await
    .unwrap()
    .unwrap();
    bind_next_attempt(&mut c.f);
    let next = issue_opencode(&c.f, Some(&head));
    c.request = prepare_with(&c.f, next).await;
    assert_opencode_delivery(&c, "1", &renewed).await;
}

#[tokio::test]
async fn opencode_api_key_refuses_chatgpt_auth_write_back_and_ollama_refuses_material() {
    let login = opencode_login("fixture-account", NOW + 20_000);
    for kind in [CredentialKind::ApiKey, CredentialKind::SubscriptionLogin] {
        let bytes = if kind == CredentialKind::ApiKey {
            SECRET
        } else {
            login.as_slice()
        };
        let (mut c, _) = opencode_case("openai", kind, bytes).await;
        if kind == CredentialKind::ApiKey {
            let response = fetch(&c).await;
            assert_eq!(response.status(), StatusCode::OK);
            assert!(
                !response
                    .headers()
                    .contains_key(material_api::VERSION_HEADER)
            );
            assert_eq!(
                write_back_opencode(&c, 0, &login).await.0,
                StatusCode::CONFLICT
            );
        }
        // Even with an otherwise valid OpenAI credential and delivery route,
        // switching the selection to Ollama must never issue a material lease.
        c.f.selection.choice.provider = "ollama".into();
        for credential_provider in ["openai", "ollama"] {
            let registry = c.f.state.config.intelligence.as_ref().unwrap();
            let mut intelligence = registry.config.clone();
            intelligence.credentials[0].credential.provider = credential_provider.into();
            let registry = intelligence.load().unwrap();
            assert!(matches!(
                material::issue_for_selection_from(
                    &registry,
                    &c.f.selection,
                    &c.f.profiled.offer.binding,
                    Uuid::new_v4(),
                    NOW,
                    NOW + 1000,
                    Some(BackendKind::DockerLocal),
                    None,
                ),
                Err(material::MaterialError::Scope)
            ));
        }
    }
}

#[tokio::test]
async fn private_delivery_retimes_original_expiry_without_grant_or_secret_receipt() {
    let c = setup().await;
    let pool = c.f.db.pool().await;
    let before: Value =
        sqlx::query_scalar("SELECT state FROM profiled_authority_hot WHERE attempt_id=$1")
            .bind(c.request.binding.attempt_id)
            .fetch_one(&pool)
            .await
            .unwrap();
    for elapsed in [0, 500] {
        c.f.time.store((NOW + elapsed) as i64, Ordering::SeqCst);
        let response = fetch(&c).await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers()["cache-control"], "no-store");
        assert_eq!(
            response.headers()["content-type"],
            "application/octet-stream"
        );
        let metadata = response.headers()[material_api::METADATA_HEADER].as_bytes();
        assert!(metadata.len() <= material_api::MAX_METADATA_HEADER_BYTES);
        let metadata: MaterialDelivery =
            serde_json::from_slice(&URL_SAFE_NO_PAD.decode(metadata).unwrap()).unwrap();
        assert_eq!(metadata.clock.expires_at_ms, NOW + 1000);
        assert_eq!(metadata.clock.valid_for_ms, 1000 - elapsed);
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        assert_eq!(&bytes[..], SECRET);
        metadata
            .verify_received(&c.request.binding, &bytes, 1_000_000, 2_000_000)
            .unwrap();
        assert!(
            metadata
                .verify_received(&c.request.binding, &bytes, 1_000_000, 1_001_000_000)
                .is_err()
        );
    }
    let after: Value =
        sqlx::query_scalar("SELECT state FROM profiled_authority_hot WHERE attempt_id=$1")
            .bind(c.request.binding.attempt_id)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(before, after);
    let receipts: i64 = sqlx::query_scalar("SELECT count(*) FROM admission_material_receipts")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(receipts, 0);
    c.f.time.store((NOW + 1000) as i64, Ordering::SeqCst);
    let response = fetch(&c).await;
    assert_eq!(response.status(), StatusCode::CONFLICT);
    assert!(
        !response
            .headers()
            .contains_key(material_api::METADATA_HEADER)
    );
    assert!(
        !response
            .into_body()
            .collect()
            .await
            .unwrap()
            .to_bytes()
            .windows(SECRET.len())
            .any(|v| v == SECRET)
    );
    assert_eq!(
        aq_server::admission::classify("/v1/worker/profiled/material"),
        aq_server::admission::Class::Bulk
    );
}
#[tokio::test]
async fn missing_changed_and_revoked_material_never_falls_back_to_installed_credentials() {
    let c = setup().await;
    std::fs::write(&c.path, b"changed").unwrap();
    assert_eq!(fetch(&c).await.status(), StatusCode::CONFLICT);
    std::fs::remove_file(&c.path).unwrap();
    assert_eq!(fetch(&c).await.status(), StatusCode::CONFLICT);
    std::fs::write(&c.path, SECRET).unwrap();
    std::fs::set_permissions(&c.path, std::fs::Permissions::from_mode(0o600)).unwrap();
    sqlx::query("UPDATE admission_material_leases SET state='revoked' WHERE lease_id=$1")
        .bind(c.request.lease_id)
        .execute(&c.f.db.pool().await)
        .await
        .unwrap();
    assert_eq!(fetch(&c).await.status(), StatusCode::CONFLICT);
}
#[tokio::test]
async fn scope_current_registry_preparation_and_listener_boundaries_are_required() {
    let mut c = setup().await;
    let worker = aq_server::build_worker_router(c.f.state.clone());
    assert_eq!(
        post(
            worker.clone(),
            "/v1/worker/profiled/material",
            json!(c.request),
            None
        )
        .await
        .status(),
        StatusCode::UNAUTHORIZED
    );
    let original = c.request.binding.clone();
    c.request.binding.offer_id = Uuid::new_v4();
    assert_eq!(fetch(&c).await.status(), StatusCode::CONFLICT);
    c.request.binding = original;
    let response = post(
        aq_server::build_admin_router(c.f.state.clone()),
        "/v1/worker/profiled/material",
        json!(c.request),
        None,
    )
    .await;
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    let response = worker
        .oneshot(
            Request::post("/v1/worker/profiled/material")
                .header("content-type", "application/json")
                .header("authorization", format!("Bearer {}", c.f.credential))
                .body(Body::from(vec![b' '; material_api::MAX_REQUEST_BYTES + 1]))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::PAYLOAD_TOO_LARGE);
    sqlx::query("UPDATE intelligence_registry SET config_digest=$1 WHERE singleton=TRUE")
        .bind("f".repeat(64))
        .execute(&c.f.db.pool().await)
        .await
        .unwrap();
    assert_eq!(fetch(&c).await.status(), StatusCode::CONFLICT);
}
#[tokio::test]
async fn actual_lease_lock_wait_charges_remaining_preparation_ttl() {
    let c = setup().await;
    let pool = c.f.db.pool().await;
    let mut blocked = pool.begin().await.unwrap();
    sqlx::query("SELECT lease_id FROM admission_material_leases WHERE lease_id=$1 FOR UPDATE")
        .bind(c.request.lease_id)
        .execute(&mut *blocked)
        .await
        .unwrap();
    let state = c.f.state.clone();
    let request = c.request.clone();
    let credential = c.f.credential.clone();
    let task = tokio::spawn(async move {
        post(
            aq_server::build_worker_router(state),
            "/v1/worker/profiled/material",
            json!(request),
            Some(&credential),
        )
        .await
    });
    let end = tokio::time::Instant::now() + Duration::from_secs(2);
    loop {
        let waiting:bool=sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM pg_stat_activity WHERE datname=current_database() AND wait_event_type='Lock' AND query LIKE 'SELECT m.* FROM admission_material_leases m JOIN%')").fetch_one(&pool).await.unwrap();
        if waiting {
            break;
        }
        assert!(
            tokio::time::Instant::now() < end,
            "material fetch did not reach lease lock"
        );
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    c.f.time.store((NOW + 1000) as i64, Ordering::SeqCst);
    blocked.commit().await.unwrap();
    let response = task.await.unwrap();
    assert_eq!(response.status(), StatusCode::CONFLICT);
    assert!(
        !response
            .headers()
            .contains_key(material_api::METADATA_HEADER)
    );
}

#[tokio::test]
async fn credential_rotation_during_observed_node_wait_denies_material() {
    let c = setup().await;
    let pool = c.f.db.pool().await;
    let mut blocked = pool.begin().await.unwrap();
    sqlx::query("SELECT id FROM nodes WHERE id=$1 FOR UPDATE")
        .bind(c.f.node.node_id)
        .execute(&mut *blocked)
        .await
        .unwrap();
    let blocker: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *blocked)
        .await
        .unwrap();
    let state = c.f.state.clone();
    let request = c.request.clone();
    let credential = c.f.credential.clone();
    let task = tokio::spawn(async move {
        post(
            aq_server::build_worker_router(state),
            "/v1/worker/profiled/material",
            json!(request),
            Some(&credential),
        )
        .await
    });
    let end = tokio::time::Instant::now() + Duration::from_secs(2);
    loop {
        let waiting:bool=sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM pg_stat_activity WHERE datname=current_database() AND $1=ANY(pg_blocking_pids(pid)))").bind(blocker).fetch_one(&pool).await.unwrap();
        if waiting {
            break;
        }
        assert!(
            tokio::time::Instant::now() < end,
            "material fetch did not reach node lock"
        );
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    sqlx::query("UPDATE nodes SET credential_hash=$2 WHERE id=$1")
        .bind(c.f.node.node_id)
        .bind(aq_server::tokens::verifier("rotated-synthetic-credential"))
        .execute(&mut *blocked)
        .await
        .unwrap();
    blocked.commit().await.unwrap();
    let response = task.await.unwrap();
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    assert!(
        !response
            .headers()
            .contains_key(material_api::METADATA_HEADER)
    );
    assert!(
        !response
            .into_body()
            .collect()
            .await
            .unwrap()
            .to_bytes()
            .windows(SECRET.len())
            .any(|v| v == SECRET)
    );
}

#[tokio::test]
async fn revoked_preparation_and_missing_plan_refuse_even_when_lease_remains_admitted() {
    let c = setup().await;
    let pool = c.f.db.pool().await;
    sqlx::query("UPDATE profiled_authority_hot SET state=jsonb_set(state,'{revoked}','true') WHERE attempt_id=$1").bind(c.request.binding.attempt_id).execute(&pool).await.unwrap();
    assert_eq!(fetch(&c).await.status(), StatusCode::CONFLICT);
    let c = setup().await;
    let pool = c.f.db.pool().await;
    sqlx::query("UPDATE profiled_authority_hot SET state=jsonb_set(state,'{preparation_operation_id}','null') WHERE attempt_id=$1").bind(c.request.binding.attempt_id).execute(&pool).await.unwrap();
    assert_eq!(fetch(&c).await.status(), StatusCode::CONFLICT);
}
/// Installs a current Preparation-scope permit for `binding` without the accept
/// route, so the lease fences are exercised against chosen sandbox/generation.
async fn permit(
    f: &Fixture,
    binding: &aq_session_protocol::LaunchBinding,
    generation: u64,
    sandbox: Uuid,
) -> aq_admission_sandbox::sandbox::DelegatedPermit {
    use aq_admission_sandbox::sandbox::*;
    use aq_server::delegated_permits::{CredentialKey, runtime, storage};
    let mut origin = binding.clone();
    origin.assignment_generation = generation;
    let authority = PreparationAuthority {
        profile: PhaseProfile::PhaseV2,
        accepted_receipt_digest: aq_admission_sandbox::Digest::of(b"synthetic-accept"),
        binding: origin,
        issued_at_ms: NOW,
        preparation_deadline_ms: NOW + 1000,
    };
    let id = Uuid::new_v4();
    let p = DelegatedPermit {
        schema_version: 1,
        permit_id: id,
        credential: CredentialKey::new([7; 32]).credential(id).unwrap(),
        binding: PermitBinding {
            attempt_id: binding.attempt_id,
            grant_generation: generation,
            sandbox_id: sandbox,
            channel_id: Uuid::new_v4(),
            node: aq_admission_sandbox::transport::WorkerIdentity {
                node_id: f.node.node_id,
                boot_id: f.node.boot_id,
            },
        },
        scope: PermitScope::Preparation,
        issued_at_ms: NOW,
        expires_at_ms: NOW + 1000,
        hard_deadline_ms: NOW + 1000,
    };
    let pool = f.db.pool().await;
    let mut tx = pool.begin().await.unwrap();
    let record = storage::insert_locked(&mut tx, Uuid::new_v4(), [9; 32], &p)
        .await
        .unwrap();
    let current = runtime::Current {
        record,
        preparation: Some(authority),
        authority: None,
        revision: 1,
        registration: None,
    };
    sqlx::query("INSERT INTO delegated_permit_current(permit_id,state) VALUES($1,$2)")
        .bind(id)
        .bind(json!(current))
        .execute(&mut *tx)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    p
}
async fn fetch_with(
    f: &Fixture,
    request: &MaterialFetch,
    p: &aq_admission_sandbox::sandbox::DelegatedPermit,
) -> axum::response::Response {
    aq_server::build_worker_router(f.state.clone())
        .oneshot(
            Request::post("/v1/worker/profiled/material")
                .header("content-type", "application/json")
                .header("authorization", format!("Bearer {}", p.credential.expose()))
                .header(
                    "aq-runner-channel",
                    serde_json::to_string(&p.binding).unwrap(),
                )
                .body(Body::from(serde_json::to_vec(request).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap()
}
/// Moves the fixture to a fresh attempt on the same node and boot, as
/// `dashboard_search` does, and prepares its own admitted lease.
async fn second_attempt(f: &mut Fixture) -> MaterialFetch {
    bind_next_attempt(f);
    prepare(f).await
}

fn bind_next_attempt(f: &mut Fixture) {
    let task = Uuid::new_v4();
    let attempt = Uuid::new_v4();
    let session = aq_session_protocol::SessionIdentity::Remote {
        node_id: f.node.node_id,
        boot_id: f.node.boot_id,
        attempt_id: attempt,
        assignment_generation: 1,
        session_id: Uuid::new_v4(),
    };
    f.selection.lineage.task_id = task;
    f.decision = Uuid::new_v4();
    f.profiled.offer.binding.attempt_id = attempt;
    f.profiled.offer.binding.offer_id = Uuid::new_v4();
    f.profiled.offer.binding.session = session.clone();
    f.profiled.offer.manifest.bindings.session = session;
    f.profiled.offer.manifest.bindings.attempt_id = attempt;
    f.profiled.offer.manifest.bindings.task_id = task;
    f.profiled.offer.manifest.selection_explanation.digest =
        aq_selection::digest(&f.selection).unwrap();
    f.profiled.offer.binding.execution_spec_digest = aq_selection::digest(
        &json!({"schema_version":1,"kind":"synthetic_profiled_authority_fixture","task_id":task}),
    )
    .unwrap();
    f.profiled.offer.binding.launch_manifest_digest =
        aq_session_protocol::canonical_digest(&f.profiled.offer.manifest).unwrap();
}
#[tokio::test]
async fn lease_bound_to_permit_refuses_other_attempt() {
    let mut c = setup().await;
    let a = c.request.clone();
    let generation = a.binding.assignment_generation;
    let owner = permit(&c.f, &a.binding, generation, Uuid::new_v4()).await;
    // Same attempt, another sandbox and grant generation: still not the permit
    // the lease was issued for.
    let other_sandbox = permit(&c.f, &a.binding, generation + 1, Uuid::new_v4()).await;
    let pool = c.f.db.pool().await;
    // Exactly what accept-time issuance records for the attempt's lease.
    sqlx::query("UPDATE admission_material_leases SET permit_id=$1 WHERE lease_id=$2")
        .bind(owner.permit_id)
        .bind(a.lease_id)
        .execute(&pool)
        .await
        .unwrap();
    assert!(
        sqlx::query("UPDATE admission_material_leases SET permit_id=$1 WHERE lease_id=$2")
            .bind(other_sandbox.permit_id)
            .bind(a.lease_id)
            .execute(&pool)
            .await
            .is_err(),
        "a lease binding is set once"
    );
    let b = second_attempt(&mut c.f).await;
    let other_attempt = permit(
        &c.f,
        &b.binding,
        b.binding.assignment_generation,
        Uuid::new_v4(),
    )
    .await;
    assert!(
        sqlx::query("UPDATE admission_material_leases SET permit_id=$1 WHERE lease_id=$2")
            .bind(owner.permit_id)
            .bind(b.lease_id)
            .execute(&pool)
            .await
            .is_err(),
        "a lease cannot be bound to another attempt's permit"
    );
    assert_eq!(
        fetch_with(&c.f, &a, &other_sandbox).await.status(),
        StatusCode::CONFLICT
    );
    // Same node and boot, another attempt: its own binding naming our lease,
    // and our binding under its permit, are both refused.
    let mut cross = b.clone();
    cross.lease_id = a.lease_id;
    assert_eq!(
        fetch_with(&c.f, &cross, &other_attempt).await.status(),
        StatusCode::CONFLICT
    );
    assert_eq!(
        fetch_with(&c.f, &a, &other_attempt).await.status(),
        StatusCode::FORBIDDEN
    );
    // An unbound lease is never permit-deliverable; the node path still is.
    assert_eq!(
        fetch_with(&c.f, &b, &other_attempt).await.status(),
        StatusCode::CONFLICT
    );
    let node = post(
        aq_server::build_worker_router(c.f.state.clone()),
        "/v1/worker/profiled/material",
        json!(b),
        Some(&c.f.credential),
    )
    .await;
    assert_eq!(node.status(), StatusCode::OK);
    let response = fetch_with(&c.f, &a, &owner).await;
    assert_eq!(response.status(), StatusCode::OK);
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    assert_eq!(&bytes[..], SECRET);
    c.request = a.clone();
    assert_eq!(fetch(&c).await.status(), StatusCode::OK);
    sqlx::query("UPDATE delegated_permits SET revoked=TRUE WHERE permit_id=$1")
        .bind(owner.permit_id)
        .execute(&pool)
        .await
        .unwrap();
    assert_ne!(fetch_with(&c.f, &a, &owner).await.status(), StatusCode::OK);
}
