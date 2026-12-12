use super::*;
use aq_server::profiled_execution::definitions::Definition;
use toml::{Table, Value as Toml};

const CLEAN: &str = r#"
format_version = 1
environment = "development"
[server]
admin_bind = "127.0.0.1:0"
worker_bind = "127.0.0.1:0"
public_origin = "http://127.0.0.1:8080"
[auth]
mode = "dev"
dev_email = "owner@localhost"
[bootstrap]
enabled = false
[intelligence]
revision = 30
[profiled_execution]
revision = 30
qualified_runtimes = []
projects = []
"#;

fn definition(artifact: ArtifactRef, body: String) -> Definition {
    Definition::new(artifact, aq_admission::ArtifactKind::Definition, body).unwrap()
}

fn fixture(key: &std::path::Path, node: Uuid) -> (IntelligenceConfig, Vec<Definition>) {
    let mut reg = registry(Some(key.to_owned()));
    reg.revision = 30;
    reg.credentials = [("anthropic", "claude"), ("openai", "codex")]
        .map(|(provider, harness)| {
            let mut c = reg.credentials[0].clone();
            c.kind = aq_selection::CredentialKind::SubscriptionLogin;
            c.credential.provider = provider.into();
            c.credential.profile = serde_json::from_value(reference(harness)).unwrap();
            c.credential.revision = 3;
            c.allowed_node_ids = vec![node];
            c
        })
        .to_vec();
    let mut bodies = Vec::new();
    for version in 27..=30 {
        let (mut adapter, body) = composite("claude");
        // Preserve whitespace as well as the JSON content.
        let body = format!("{body}\n{}", " ".repeat(version - 26));
        let version = version.to_string();
        adapter.version = Text::new(&version).unwrap();
        adapter.digest = Digest::of(body.as_bytes());
        bodies.push(definition(adapter.clone(), body));
        let mut harness = entry("claude", &adapter);
        harness.qualification.version = Text::new(&version).unwrap();
        reg.qualified_harnesses.push(harness);
        if version != "27" {
            let (adapter, body) = composite("codex");
            if version == "28" {
                bodies.push(definition(adapter.clone(), body));
            }
            let mut harness = entry("codex", &adapter);
            harness.qualification.version = Text::new(version).unwrap();
            reg.qualified_harnesses.push(harness);
        }
    }
    let startup = serde_json::from_value(json!({"id": "aq.agent-result-startup", "version": "1",
        "digest": Digest::of(STARTUP.as_bytes())}))
    .unwrap();
    bodies.push(definition(startup, STARTUP.into()));
    let accounts = [
        spec("anthropic", "claude_oauth_token"),
        spec("openai", "codex_chatgpt_auth"),
    ]
    .into_iter()
    .map(|spec| Record {
        id: Uuid::new_v4(),
        sequence: 1,
        spec,
        enabled: true,
        imported_credential: None,
    })
    .collect::<Vec<_>>();
    let base = Base {
        definitions: Vec::new(),
        harnesses: &[],
        sources: &[],
    };
    reg.accounting.sources = aq_provider_records::generate(&accounts, &base)
        .unwrap()
        .sources;
    (reg, bodies)
}

fn config_with(reg: &IntelligenceConfig, bodies: &[Definition]) -> String {
    let mut table: Table = CLEAN.parse().unwrap();
    let intelligence = table["intelligence"].as_table_mut().unwrap();
    intelligence.insert(
        "credentials".into(),
        Toml::try_from(&reg.credentials).unwrap(),
    );
    intelligence.insert(
        "qualified_harnesses".into(),
        Toml::try_from(&reg.qualified_harnesses).unwrap(),
    );
    let accounting = Table::from_iter([(
        "sources".into(),
        Toml::try_from(&reg.accounting.sources).unwrap(),
    )]);
    intelligence.insert("accounting".into(), Toml::Table(accounting));
    table["profiled_execution"]
        .as_table_mut()
        .unwrap()
        .insert("definition_bodies".into(), Toml::try_from(bodies).unwrap());
    table.to_string()
}

#[tokio::test]
async fn cutover_restarts_from_records_with_the_same_admission_identities() {
    let (db, old, _) = setup(registry(None)).await;
    let node = Node::enroll(&db, &old, "cutover-node", "cutover").await;
    node.identify(&old).await;
    let vault = tempfile::tempdir().unwrap();
    let config_path = vault.path().join("config.toml");
    let key = vault.path().join("fixture-material");
    std::fs::write(&key, b"fixture material").unwrap();
    std::fs::set_permissions(&key, std::fs::Permissions::from_mode(0o600)).unwrap();
    let (reg, bodies) = fixture(&key, node.identity.node_id);
    std::fs::write(&config_path, config_with(&reg, &bodies)).unwrap();
    let before = aq_server::config::load(vault.path()).unwrap();
    let old_registry = before.intelligence.as_ref().unwrap().clone();
    let old_policy = before
        .profiled_execution
        .as_ref()
        .unwrap()
        .configuration_digest()
        .unwrap();
    let old_app = aq_server::build_admin_router(AppState {
        config: Arc::new(before),
        ..old.clone()
    });
    assert_eq!(register(&old_app, Session::Owner).await, StatusCode::OK);
    let pool = db.pool().await;
    let registry_revision = || {
        sqlx::query_scalar::<_, i64>("SELECT revision FROM intelligence_registry WHERE singleton")
            .fetch_one(&pool)
    };
    let original_revision = registry_revision().await.unwrap();

    let start = || async {
        let config = aq_server::config::load_for_start(vault.path()).unwrap();
        aq_server::build_state(config, old.store.clone(), reqwest::Client::new()).await
    };
    let first = start().await.unwrap();
    let mut conn = pool.acquire().await.unwrap();
    let records = aq_provider_records::store::load(&mut conn).await.unwrap();
    assert_eq!(records.len(), 2);
    for (record, credential) in records.iter().zip(&reg.credentials) {
        assert_eq!(record.credential().unwrap(), *credential);
    }
    for d in &bodies {
        let artifact = d.artifact();
        let pinned = aq_provider_records::store::definition(
            &mut conn,
            artifact.id.as_str(),
            artifact.version.as_str(),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(
            pinned,
            (artifact.digest.as_str().to_owned(), d.body().into())
        );
    }
    let error = start()
        .await
        .err()
        .expect("legacy sections must be refused")
        .to_string();
    for name in [
        "intelligence.credentials",
        "intelligence.qualified_harnesses",
        "intelligence.accounting.sources",
        "profiled_execution.definition_bodies",
    ] {
        assert!(error.contains(name), "{error}");
    }

    std::fs::write(&config_path, CLEAN).unwrap();
    let restarted = start().await.unwrap();
    assert_eq!(registry_revision().await.unwrap(), original_revision);
    for state in [&first, &restarted] {
        let registry = state.intelligence().unwrap();
        assert_eq!(registry.digest().unwrap(), old_registry.digest().unwrap());
        assert_eq!(registry.credentials, old_registry.credentials);
        assert_eq!(
            registry.config.observation_catalog(),
            old_registry.config.observation_catalog()
        );
        let profiled = state.config.profiled_execution.as_ref().unwrap();
        assert_eq!(profiled.configuration_digest().unwrap(), old_policy);
        for (d, original) in profiled.definition_bodies.iter().zip(&bodies) {
            assert_eq!(d.artifact(), original.artifact());
            assert_eq!(d.body(), original.body());
        }
        for harness in &registry.config.qualified_harnesses {
            assert!(result_startup_accepts(
                &harness.adapter,
                &profiled.definition_bodies
            ));
        }
    }
    let worker = aq_server::build_worker_router(restarted);
    let mut report = node.inventory_body();
    report["qualifications"] = json!(
        reg.qualified_harnesses
            .iter()
            .map(|h| &h.qualification)
            .collect::<Vec<_>>()
    );
    report["credentials"] = json!(reg.credentials.iter().map(|c| json!({
        "profile": c.credential.profile, "credential_revision": c.credential.revision, "available": true,
    })).collect::<Vec<_>>());
    let (status, inventory) = node.submit(&worker, report).await;
    assert_eq!(status, StatusCode::OK, "{inventory}");
    assert_eq!(inventory["harnesses"].as_array().unwrap().len(), 7);
    assert_eq!(
        inventory["credential_bindings"].as_array().unwrap().len(),
        2
    );
}
