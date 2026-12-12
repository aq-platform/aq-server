//! Spec 0022 §2 (feature `provider_records`): provider records, generated
//! definitions and accounting sources, applied without a restart.
use super::*;
use aq_provider_records::{Base, LocalEndpoint, Machines, Record, Spec};
use aq_selection::InstalledHarness;
use aq_server::profiled_execution::producer::result_startup_accepts;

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
        let generated = aq_provider_records::generate(&records, &base).unwrap();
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

/// `provider.add` for Google subscription login: a record, its credential,
/// accounting source and installed registry, seen by another server view at
/// its next admission fence without a restart. A replay answers the same.
#[tokio::test]
async fn provider_add_applies_at_the_next_fence_without_a_restart() {
    let (db, state, app) = setup(registry(None)).await;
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
    let live = state.intelligence().unwrap();
    let google = (live.credentials.iter())
        .find(|c| c.provider == "google")
        .expect("record credential in the live registry");
    assert_eq!(google.kind, aq_selection::CredentialKind::SubscriptionLogin);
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
    let mut conn = db.pool().await.acquire().await.unwrap();
    aq_server::provider_records::refresh(&other, &mut conn)
        .await
        .unwrap();
    assert_eq!(
        other.intelligence().unwrap().digest().unwrap(),
        live.digest().unwrap()
    );
    let other_app = aq_server::build_admin_router(other);
    assert_eq!(register(&other_app, Session::Owner).await, StatusCode::OK);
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
