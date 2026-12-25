//! Spec 0022 §2 (feature `provider_records`): provider records, generated
//! definitions and accounting sources, applied without a restart.
use super::*;
use aq_provider_records::{Base, LocalEndpoint, Machines, Record, Spec};
use aq_selection::InstalledHarness;
use aq_server::profiled_execution::producer::result_startup_accepts;

mod cutover;
mod sign_in;

const STARTUP: &str = include_str!("../../fixtures/agent-result-startup-v1.md");

fn reference(id: &str) -> Value {
    json!({"id": id, "version": "1", "digest": Digest::of(id.as_bytes())})
}
/// The docker-local composite adapter body of `harness`, as configured today.
fn composite(harness: &str) -> (ArtifactRef, String) {
    let h = aq_harness_catalog::catalog().harness(harness).unwrap();
    let mut body = json!({"schema_version": 1, "profile": h.result_profile,
        "runtime": reference("runtime-code"), "environment": reference("environment"),
        "client_manifest": reference("aq.agent-result-client-installation"),
        "client_executable": reference("client"),
        "contract": {"id": "aq.agent-result-local", "version": "1",
            "digest": "4fe711c405ead85b55a54de2d7446b2c106c4b8809b16bc57497ba2af1d35ef9"},
        "recipe": {"id": h.recipe.id, "version": h.recipe.version, "digest": h.recipe.digest},
        "permission_digest": Digest::of(b"permission plan"), "reserved_client_bytes": 67108864});
    body.sort_all_objects();
    let body = body.to_string();
    let adapter = serde_json::from_value(
        json!({"id": h.adapter_id, "version": "1", "digest": Digest::of(body.as_bytes())}),
    )
    .unwrap();
    (adapter, body)
}
fn entry(harness: &str, adapter: &ArtifactRef) -> InstalledHarness {
    let h = aq_harness_catalog::catalog().harness(harness).unwrap();
    serde_json::from_value(json!({"harness": harness, "cli_version": h.cli_version,
        "adapter": adapter, "environment": reference("environment"),
        "qualification": reference(&format!("{harness}-q")), "failure_classifier": null,
        "capabilities": [{"id": "aq.harness.startup-context", "version": 1},
            {"id": "aq.harness.container-confinement", "version": 1}],
        "limits": {"context_bytes": 8192, "max_output_tokens": 128, "wall_time_ms": 60000,
            "memory_bytes": 268435456, "cpu_millis": 60000, "process_limit": 8,
            "hard_cost_enforcer": null}}))
    .unwrap()
}
fn spec(provider: &str, kind: &str) -> Spec {
    Spec {
        provider: provider.into(),
        credential_kind: kind.into(),
        account_reference: format!("{provider}-owner"),
        endpoint_reference: format!("{provider}-endpoint"),
        machines: Machines::all(),
        source_file: None,
        local_endpoints: Vec::new(),
    }
}
fn add_body(spec: &Spec) -> Value {
    let mut body = serde_json::to_value(spec).unwrap();
    body["operation_id"] = json!(Uuid::new_v4());
    body
}

/// Every catalog harness's generated composite adapter passes the server's
/// result-startup opt-in, and the worker's report of its generated
/// qualification passes the inventory match.
#[test]
fn generated_definitions_pass_result_startup_and_inventory_for_every_harness() {
    let records: Vec<_> = [
        ("anthropic", "claude_oauth_token"),
        ("openai", "codex_chatgpt_auth"),
        ("openai", "opencode_chatgpt_auth"),
        ("google", "antigravity_oauth_token"),
    ]
    .iter()
    .enumerate()
    .map(|(n, (provider, kind))| Record {
        id: Uuid::from_u128(n as u128 + 1),
        sequence: n as u64 + 1,
        spec: spec(provider, kind),
        enabled: true,
        imported_credential: None,
    })
    .collect();
    let startup = aq_server::profiled_execution::definitions::Definition::new(
        serde_json::from_value(json!({"id": "aq.agent-result-startup", "version": "1",
            "digest": Digest::of(STARTUP.as_bytes())}))
        .unwrap(),
        aq_admission::ArtifactKind::Definition,
        STARTUP.into(),
    )
    .unwrap();
    let mut seen = std::collections::BTreeSet::new();
    // A configured harness is not generated again, so two bases cover all four.
    for configured in ["codex", "claude"] {
        let (adapter, body) = composite(configured);
        let harnesses = [entry(configured, &adapter)];
        let base = Base {
            definitions: vec![(&adapter, body.as_str())],
            harnesses: &harnesses,
            sources: &[],
        };
        let original = aq_provider_records::generate(&records, &base).unwrap();
        let prior = original
            .harnesses
            .iter()
            .find(|h| h.harness == "antigravity")
            .unwrap();
        let generated = aq_provider_records::generate_with_native_terminal(
            &records,
            &base,
            Some(&prior.qualification),
        )
        .unwrap();
        assert_eq!(generated.harnesses.len(), original.harnesses.len() + 1);
        let composed = aq_provider_records::compose(None, &records, &generated)
            .unwrap()
            .unwrap();
        let definitions: Vec<_> = (generated.definitions.iter())
            .map(|d| {
                aq_server::profiled_execution::definitions::Definition::new(
                    d.artifact.clone(),
                    aq_admission::ArtifactKind::Definition,
                    d.body.clone(),
                )
                .unwrap()
            })
            .chain([startup.clone()])
            .collect();
        for h in &generated.harnesses {
            assert!(
                result_startup_accepts(&h.adapter, &definitions),
                "{} adapter refused by result startup",
                h.harness
            );
            let listed = composed
                .installed_harnesses(std::slice::from_ref(&h.qualification))
                .unwrap();
            assert_eq!(listed[0].harness, h.harness);
            seen.insert(h.harness.clone());
        }
    }
    assert_eq!(
        seen.into_iter().collect::<Vec<_>>(),
        ["antigravity", "claude", "codex", "opencode"]
    );
}

async fn setup_with_environment() -> (TestDb, AppState, Router) {
    let (db, state, _) = setup(registry(None)).await;
    let (adapter, body) = composite("claude");
    let mut config = (*state.config).clone();
    let mut intelligence = config.intelligence.as_ref().unwrap().config.clone();
    intelligence
        .qualified_harnesses
        .push(entry("claude", &adapter));
    config.intelligence = Some(Arc::new(intelligence.load().unwrap()));
    config.profiled_execution = Some(Arc::new(
        aq_server::profiled_execution::config::ProfiledConfig {
            revision: 1,
            qualified_runtimes: vec![],
            projects: vec![],
            definition_bodies: vec![
                aq_server::profiled_execution::definitions::Definition::new(
                    adapter,
                    aq_admission::ArtifactKind::Definition,
                    body,
                )
                .unwrap(),
            ],
        },
    ));
    let state = AppState {
        config: Arc::new(config),
        ..state
    };
    let app = aq_server::build_admin_router(state.clone());
    (db, state, app)
}

/// `provider.add` for Google subscription login: a record, its credential,
/// accounting source and installed registry, seen by another server view at
/// its next admission fence without a restart. A replay answers the same.
#[tokio::test]
async fn provider_add_applies_at_the_next_fence_without_a_restart() {
    let (db, state, app) = setup_with_environment().await;
    assert_eq!(register(&app, Session::Owner).await, StatusCode::OK);
    let body = add_body(&spec("google", "antigravity_oauth_token"));
    let (status, added) = call(
        &app,
        "/api/provider-records",
        Some(body.clone()),
        Session::Owner,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{added}");
    assert_eq!(added["provider"], "google");
    assert_eq!(added["harnesses"], json!(["antigravity"]));
    assert_eq!(
        added["generated"]["accounting_sources"][0]["harness"],
        "antigravity"
    );
    let (status, again) = call(&app, "/api/provider-records", Some(body), Session::Owner).await;
    assert_eq!((status, &again), (StatusCode::OK, &added));
    assert_eq!(added["generated"]["harnesses"][0]["harness"], "antigravity");
    let stored: Vec<(String, String, String, String)> = sqlx::query_as(
        "SELECT artifact_id,version,digest,body FROM provider_generated_definitions",
    )
    .fetch_all(&db.pool().await)
    .await
    .unwrap();
    assert_eq!(stored.len(), 3, "replay keeps exactly three definitions");
    let adapter: ArtifactRef =
        serde_json::from_value(added["generated"]["harnesses"][0]["adapter"].clone()).unwrap();
    let qualification: ArtifactRef =
        serde_json::from_value(added["generated"]["harnesses"][0]["qualification"].clone())
            .unwrap();
    let profile: ArtifactRef = serde_json::from_value(added["credential_profile"].clone()).unwrap();
    for artifact in [&adapter, &qualification, &profile] {
        let rows: Vec<_> = stored
            .iter()
            .filter(|(id, version, _, _)| {
                id == artifact.id.as_str() && version == artifact.version.as_str()
            })
            .collect();
        assert_eq!(rows.len(), 1, "one row per intended definition");
        let (_, _, digest, body) = rows[0];
        assert_eq!(digest, artifact.digest.as_str());
        assert_eq!(Digest::of(body.as_bytes()), artifact.digest);
    }
    let mut expected_profile = json!({
        "schema_version": 1, "record": added["record_id"], "provider": "google",
        "credential_kind": "antigravity_oauth_token", "account_reference": "google-owner",
        "endpoint_reference": "google-endpoint",
    });
    expected_profile.sort_all_objects();
    let profile_body = &stored
        .iter()
        .find(|(id, _, _, _)| id == profile.id.as_str())
        .unwrap()
        .3;
    assert_eq!(profile_body, &expected_profile.to_string());
    let live = state.intelligence().unwrap();
    let google = (live.credentials.iter())
        .find(|c| c.provider == "google")
        .expect("record credential in the live registry");
    assert_eq!(google.kind, aq_selection::CredentialKind::SubscriptionLogin);
    assert_eq!(google.profile, profile);
    assert!(
        live.config
            .accounting
            .source("google", "antigravity")
            .is_some()
    );
    let (status, installed) = call(&app, "/api/intelligence/registry", None, Session::Owner).await;
    assert_eq!(status, StatusCode::OK, "{installed}");
    assert!(installed["credentials"].to_string().contains("google"));
    // Another server process: the configuration as started, no live view.
    let mut cold = (*state.config).clone();
    cold.provider_records = Default::default();
    let other = AppState {
        config: Arc::new(cold),
        ..state.clone()
    };
    assert!(
        other
            .intelligence()
            .unwrap()
            .credentials
            .iter()
            .all(|c| c.provider != "google")
    );
    // Inventory uses the actual shared registry fence, without an owner
    // register call or restart of the other server view.
    let node =
        enrollment::Node::enroll(&db, &other, "provider-records-node", "provider-records").await;
    node.identify(&other).await;
    let harness = live
        .config
        .qualified_harnesses
        .iter()
        .find(|h| h.harness == "antigravity")
        .unwrap();
    assert_eq!(harness.adapter, adapter);
    assert_eq!(harness.qualification, qualification);
    let mut report = node.inventory_body();
    report["qualifications"] = json!([qualification]);
    report["credentials"] = json!([{"profile": google.profile, "credential_revision": google.revision, "available": false}]);
    let worker = aq_server::build_worker_router(other.clone());
    let (status, inventory) = node.submit(&worker, report).await;
    assert_eq!(status, StatusCode::OK, "{inventory}");
    assert_eq!(inventory["harnesses"][0]["harness"], "antigravity");
    let other_app = aq_server::build_admin_router(other.clone());
    assert_eq!(
        other.intelligence().unwrap().digest().unwrap(),
        live.digest().unwrap()
    );
    let definitions = aq_server::provider_records::generated_definitions(&other);
    assert_eq!(definitions.len(), stored.len());
    for definition in definitions.iter() {
        let artifact = definition.artifact();
        assert!(stored.contains(&(
            artifact.id.as_str().to_owned(),
            artifact.version.as_str().to_owned(),
            artifact.digest.as_str().to_owned(),
            definition.body().to_owned(),
        )));
    }

    let (status, listed) = call(&other_app, "/api/provider-records", None, Session::Owner).await;
    assert_eq!(status, StatusCode::OK, "{listed}");
    assert_eq!(listed["records"].as_array().unwrap().len(), 1);
    let id = added["record_id"].as_str().unwrap();
    let (status, shown) = call(
        &other_app,
        &format!("/api/provider-records/{id}"),
        None,
        Session::Owner,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{shown}");
    assert_eq!(shown["record_id"], added["record_id"]);
    let (status, viewer) = call(&app, "/api/provider-records", None, Session::Viewer).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{viewer}");
}

/// `provider.remove` masks the record for new starts; a reserved attempt's
/// frozen view keeps it.
#[tokio::test]
async fn provider_remove_masks_new_starts_and_keeps_frozen_views() {
    let (db, state, app) = setup(registry(None)).await;
    let (status, added) = call(
        &app,
        "/api/provider-records",
        Some(add_body(&spec("anthropic", "claude_oauth_token"))),
        Session::Owner,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{added}");
    let removal = json!({"operation_id": Uuid::new_v4(), "record_id": added["record_id"]});
    let (status, removed) = call(
        &app,
        "/api/provider-records/remove",
        Some(removal),
        Session::Owner,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{removed}");
    assert_eq!(removed["enabled"], false);
    let live = state.intelligence().unwrap();
    let mut conn = db.pool().await.acquire().await.unwrap();
    let mut fresh = live.credentials.clone();
    aq_server::provider_records::mask(&mut conn, &mut fresh, false)
        .await
        .unwrap();
    let anthropic = |c: &[AuthorizedCredential]| {
        c.iter()
            .find(|c| c.provider == "anthropic")
            .unwrap()
            .enabled
    };
    assert!(!anthropic(&fresh), "masked for a new start");
    let mut reserved = live.credentials.clone();
    aq_server::provider_records::mask(&mut conn, &mut reserved, true)
        .await
        .unwrap();
    assert!(
        anthropic(&reserved),
        "a reserved attempt keeps its frozen view"
    );
    // The registry keeps the credential, so renewals still find it.
    assert!(live.credentials.iter().any(|c| c.provider == "anthropic"));
}

/// Machine scope reaches the node's credentials (inventory and selection),
/// and a local endpoint needs no credential file.
#[tokio::test]
async fn machine_scope_and_a_credential_free_local_endpoint() {
    let (_db, state, app) = setup(registry(None)).await;
    let (inside, outside) = (Uuid::from_u128(71), Uuid::from_u128(72));
    let mut scoped = spec("anthropic", "claude_oauth_token");
    scoped.machines = Machines::Only(vec![inside]);
    let mut local = spec("ollama", aq_provider_records::NONE_KIND);
    local.machines = Machines::Only(vec![inside]);
    local.local_endpoints = vec![LocalEndpoint {
        machine: inside,
        host: "127.0.0.1".into(),
        port: 11434,
    }];
    for s in [&scoped, &local] {
        let (status, body) = call(
            &app,
            "/api/provider-records",
            Some(add_body(s)),
            Session::Owner,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
    }
    let live = state.intelligence().unwrap();
    let on = |node| aq_intelligence_config::node_credentials(&live, node);
    assert_eq!(on(inside).len(), 2);
    assert!(on(outside).is_empty());
    let ollama = live
        .credentials
        .iter()
        .find(|c| c.provider == "ollama")
        .unwrap();
    assert!(ollama.provisionable, "no credential file needed");
    let mut with_file = local.clone();
    with_file.source_file = Some("/vault/ollama".into());
    with_file.account_reference = "other".into();
    let (status, body) = call(
        &app,
        "/api/provider-records",
        Some(add_body(&with_file)),
        Session::Owner,
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    let (status, body) = call(
        &app,
        "/api/provider-records",
        Some(add_body(&spec("google", "codex_chatgpt_auth"))),
        Session::Owner,
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
}

#[tokio::test]
async fn settings_membership_and_record_switches_are_one_control() {
    let (db, state, app) = setup(registry(None)).await;
    let mut ids = Vec::new();
    for account in ["first", "second"] {
        let mut s = spec("google", "antigravity_oauth_token");
        s.account_reference = account.into();
        let (status, added) = call(
            &app,
            "/api/provider-records",
            Some(add_body(&s)),
            Session::Owner,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{added}");
        ids.push(added["record_id"].clone());
    }
    for (index, id) in ids.into_iter().enumerate() {
        let (status, removed) = call(
            &app,
            "/api/provider-records/remove",
            Some(json!({"record_id": id, "operation_id": Uuid::new_v4()})),
            Session::Owner,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{removed}");
        let membership: Value =
            sqlx::query_scalar("SELECT providers FROM provider_settings WHERE singleton")
                .fetch_one(&db.pool().await)
                .await
                .unwrap();
        assert_eq!(
            membership.as_array().unwrap().contains(&json!("google")),
            index == 0
        );
        if index == 0 {
            let available =
                aq_swarm_settings::http::providers(&state.intelligence().unwrap().credentials);
            let current = aq_swarm_settings::providers::read(&db.pool().await, &available)
                .await
                .unwrap();
            let owner = sqlx::query_scalar("SELECT id FROM users WHERE role='owner'")
                .fetch_one(&db.pool().await)
                .await
                .unwrap();
            aq_swarm_settings::providers::save(
                &db.pool().await,
                owner,
                aq_swarm_settings::providers::SaveRequest {
                    operation_id: Uuid::new_v4(),
                    expected_revision: current["revision"].as_str().unwrap().into(),
                    expected_available_revision: current["available_revision"]
                        .as_str()
                        .unwrap()
                        .into(),
                    providers: serde_json::from_value(current["providers"].clone()).unwrap(),
                    codex_login_max_age_days: Some(Some(30)),
                },
                &available,
            )
            .await
            .unwrap();
            let disabled: i64 =
                sqlx::query_scalar("SELECT count(*) FROM provider_records WHERE NOT enabled")
                    .fetch_one(&db.pool().await)
                    .await
                    .unwrap();
            assert_eq!(
                disabled, 1,
                "an age-limit save preserves the removed account"
            );
        }
    }
    let available = aq_swarm_settings::http::providers(&state.intelligence().unwrap().credentials);
    let current = aq_swarm_settings::providers::read(&db.pool().await, &available)
        .await
        .unwrap();
    let owner = sqlx::query_scalar("SELECT id FROM users WHERE role='owner'")
        .fetch_one(&db.pool().await)
        .await
        .unwrap();
    aq_swarm_settings::providers::save(
        &db.pool().await,
        owner,
        aq_swarm_settings::providers::SaveRequest {
            operation_id: Uuid::new_v4(),
            expected_revision: current["revision"].as_str().unwrap().into(),
            expected_available_revision: current["available_revision"].as_str().unwrap().into(),
            providers: vec!["google".into()],
            codex_login_max_age_days: None,
        },
        &available,
    )
    .await
    .unwrap();
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM provider_records WHERE enabled")
        .fetch_one(&db.pool().await)
        .await
        .unwrap();
    assert_eq!(count, 2);
}

#[tokio::test]
async fn owner_settings_limits_are_enforced_and_rate_cards_are_stored() {
    use aq_settings::{Actor, Caller, Service, Set};
    let (db, _state, app) = setup(registry(None)).await;
    let pool = db.pool().await;
    let actor = Actor {
        caller: Caller::Owner,
        id: sqlx::query_scalar("SELECT id FROM users WHERE role='owner'")
            .fetch_one(&pool)
            .await
            .unwrap(),
        on_behalf_of: None,
    };
    let service = Service::new(&pool).with(aq_provider_records::settings::Settings(&pool));
    let set: Set = serde_json::from_value(json!({"key": "global.provider_limits", "value": {"max_records": 1, "max_machines": 2}, "expected_revision": "1", "operation_id": Uuid::new_v4()})).unwrap();
    let receipt = service.set(actor, &set, 1_000_000).await.unwrap();
    assert_eq!(receipt.revision, "2");
    assert!(service.set(actor, &set, 1_000_000).await.unwrap().replayed);
    let (status, first) = call(
        &app,
        "/api/provider-records",
        Some(add_body(&spec("google", "antigravity_oauth_token"))),
        Session::Owner,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{first}");
    let (status, second) = call(
        &app,
        "/api/provider-records",
        Some(add_body(&spec("anthropic", "claude_oauth_token"))),
        Session::Owner,
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{second}");
    let set: Set = serde_json::from_value(json!({"key": "global.rate_cards", "value": {"cards": []}, "expected_revision": "1", "operation_id": Uuid::new_v4()})).unwrap();
    assert_eq!(
        service.set(actor, &set, 1_000_000).await.unwrap().revision,
        "2"
    );
    let (revision, cards) =
        aq_provider_records::settings::rates(&mut pool.acquire().await.unwrap())
            .await
            .unwrap();
    assert_eq!(revision, 2);
    assert!(cards.is_empty());
    let mut invalid = set;
    invalid.operation_id = Uuid::new_v4();
    invalid.expected_revision = "2".into();
    invalid.value = json!({"cards": [{"invalid": true}]});
    assert!(service.set(actor, &invalid, 1_000_000).await.is_err());
}

#[test]
fn machine_scope_is_enforced_by_inventory_and_selection_without_a_secret_file() {
    use aq_intelligence_config::inventory::{
        AdmissionError, InstalledCredential, NodeAdmission, ObservedWindow,
    };
    let (inside, outside) = (Uuid::from_u128(71), Uuid::from_u128(72));
    let mut local = spec("ollama", aq_provider_records::NONE_KIND);
    local.machines = Machines::Only(vec![inside]);
    local.local_endpoints = vec![LocalEndpoint {
        machine: inside,
        host: "127.0.0.1".into(),
        port: 11434,
    }];
    let record = Record {
        id: Uuid::from_u128(1),
        sequence: 1,
        spec: local,
        enabled: true,
        imported_credential: None,
    };
    let records = [record];
    let base = Base {
        definitions: vec![],
        harnesses: &[],
        sources: &[],
    };
    let generated = aq_provider_records::generate(&records, &base).unwrap();
    let config = aq_provider_records::compose(None, &records, &generated)
        .unwrap()
        .unwrap();
    let loaded = config.load().unwrap();
    let selected = aq_intelligence_config::node_credentials(&loaded, inside);
    assert_eq!(selected.len(), 1);
    assert!(selected[0].provisionable);
    assert!(aq_intelligence_config::node_credentials(&loaded, outside).is_empty());
    let presence = [InstalledCredential {
        profile: selected[0].profile.clone(),
        credential_revision: 1,
        available: true,
    }];
    let admission = |id| NodeAdmission {
        id,
        enrolled: true,
        window: ObservedWindow::new(1, 1000).unwrap(),
    };
    assert!(
        config
            .installed_bindings(admission(inside), &presence)
            .unwrap()[0]
            .available
    );
    assert!(matches!(
        config.installed_bindings(admission(outside), &presence),
        Err(AdmissionError::Forbidden)
    ));
}

/// API import shares the operator lineage, including replay, account fencing,
/// old lease supersession, and metadata-only receipts.
#[tokio::test]
async fn login_import_versions_refusals_and_private_receipts() {
    let (db, state, _) = setup_with_environment().await;
    let dir = tempfile::tempdir().unwrap();
    let mut reg = state.config.intelligence.as_ref().unwrap().config.clone();
    reg.material_store = Some(dir.path().join("material"));
    let state = configured(&state, &reg);
    let app = aq_server::build_admin_router(state.clone());
    assert_eq!(register(&app, Session::Owner).await, StatusCode::OK);
    let (status, record) = call(
        &app,
        "/api/provider-records",
        Some(add_body(&spec("google", "antigravity_oauth_token"))),
        Session::Owner,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{record}");
    let loaded = state.intelligence().unwrap();
    let mut waiting = loaded.credentials.clone();
    aq_login_store::mask_stale(
        &mut db.pool().await.acquire().await.unwrap(),
        &loaded,
        &mut waiting,
        aq_login_store::LoginSelection::At(1_000_000),
    )
    .await
    .unwrap();
    assert!(
        !waiting
            .iter()
            .find(|c| c.provider == "google")
            .unwrap()
            .provisionable
    );
    let login = json!({"auth_method": "consumer", "id_token_email": "owner@example.com",
        "token": {"access_token": "access", "refresh_token": "refresh", "token_type": "Bearer",
            "expiry": "2026-12-12T12:00:00Z", "expires_in": 3600}});
    let request = |login: &Value| json!({"operation_id": Uuid::new_v4(), "provider": "google", "login": login.to_string()});
    let body = request(&login);
    let path = "/api/v1/commands/provider.login.import";
    let command = |body: Value| json!({"operation_id": body["operation_id"], "params": body});
    for session in [Session::Viewer, Session::OwnerWithoutCsrf] {
        let (status, _) = call(&app, path, Some(command(body.clone())), session).await;
        assert_eq!(status, StatusCode::FORBIDDEN);
    }
    let (status, first) = call(&app, path, Some(command(body.clone())), Session::Owner).await;
    assert_eq!(status, StatusCode::OK, "{first}");
    assert_eq!(first["version"], 1);
    // Google has no qualified read-only probe: explicitly unknown.
    assert_eq!(
        first["sign_in"],
        json!({"state": "unknown", "reason": "no_live_probe",
            "evidence_at_ms": null, "fresh_until_ms": null})
    );
    let (_, replay) = call(&app, path, Some(command(body.clone())), Session::Owner).await;
    assert_eq!(replay, first);
    let mut newer = login.clone();
    newer["token"]["access_token"] = json!("rotated");
    let (status, second) = call(&app, path, Some(command(request(&newer))), Session::Owner).await;
    assert_eq!(status, StatusCode::OK, "{second}");
    assert_eq!(second["version"], 2);
    let mut wrong = login.clone();
    wrong["id_token_email"] = json!("other@example.com");
    for value in [wrong, json!({"malformed": true})] {
        let (status, refused) =
            call(&app, path, Some(command(request(&value))), Session::Owner).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{refused}");
        assert!(!refused.to_string().contains("other@example.com"));
    }
    let loaded = state.intelligence().unwrap();
    let index = loaded
        .credentials
        .iter()
        .position(|c| c.provider == "google")
        .unwrap();
    let c = &loaded.credentials[index];
    let lineage = aq_login_store::read(
        &db.pool().await,
        &aq_login_store::identity(&c.profile),
        c.revision,
        loaded.fingerprints[index].as_ref().unwrap(),
    )
    .await
    .unwrap();
    assert_eq!(aq_login_store::head_version(&lineage), 2);
    assert!(
        lineage
            .entries
            .iter()
            .all(|e| e.origin == aq_login_store::Origin::Operator)
    );
    assert!(!aq_login_store::renewable(
        &lineage,
        &lineage.entries[0].content_digest
    ));
    assert!(aq_login_store::renewable(
        &lineage,
        &lineage.entries[1].content_digest
    ));
    let source = lineage
        .head_source(loaded.config.material_store.as_ref().unwrap())
        .unwrap();
    let material = aq_login_store::source_or_configured(&loaded, index, Some(&source)).unwrap();
    assert_eq!(material.bytes(), newer.to_string().as_bytes());
    let mut ready = loaded.credentials.clone();
    aq_login_store::mask_stale(
        &mut db.pool().await.acquire().await.unwrap(),
        &loaded,
        &mut ready,
        aq_login_store::LoginSelection::At(1_000_000),
    )
    .await
    .unwrap();
    assert!(
        ready
            .iter()
            .find(|c| c.provider == "google")
            .unwrap()
            .provisionable
    );
    let receipts: Vec<Value> =
        sqlx::query_scalar("SELECT response FROM provider_record_operations")
            .fetch_all(&db.pool().await)
            .await
            .unwrap();
    for receipt in receipts {
        assert!(!receipt.to_string().contains("refresh_token"));
        assert!(!receipt.to_string().contains("access_token"));
    }
    let mut conn = db.pool().await.acquire().await.unwrap();
    let mut limits = aq_provider_records::store::limits(&mut conn)
        .await
        .unwrap()
        .1;
    limits.login_max_bytes = 1;
    aq_provider_records::store::set_limits(&mut conn, 1, &limits)
        .await
        .unwrap();
    let (status, _) = call(&app, path, Some(command(request(&login))), Session::Owner).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
}

#[test]
fn upload_only_record_has_a_stable_lineage_and_default_store() {
    let record = Record {
        id: Uuid::from_u128(42),
        sequence: 1,
        spec: spec("google", "antigravity_oauth_token"),
        enabled: true,
        imported_credential: None,
    };
    let cfg = config();
    let first = aq_server::provider_records::build(&cfg, vec![record.clone()]).unwrap();
    let second = aq_server::provider_records::build(&cfg, vec![record]).unwrap();
    let first = first.registry.unwrap();
    let second = second.registry.unwrap();
    assert_eq!(
        first.config.material_store,
        Some(cfg.server.state_root.join("provider-logins"))
    );
    assert_eq!(first.fingerprints, second.fingerprints);
    assert!(first.fingerprints[0].is_some());
    assert!(aq_login_store::source_or_configured(&first, 0, None).is_err());
}
