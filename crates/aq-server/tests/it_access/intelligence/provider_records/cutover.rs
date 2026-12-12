use super::*;
use aq_server::{
    intelligence::login_import::{self, LoginFile},
    profiled_execution::definitions::Definition,
};
use std::path::Path;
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

fn fixture(keys: [&Path; 2], node: Uuid) -> (IntelligenceConfig, Vec<Definition>) {
    let mut reg = registry(None);
    reg.revision = 30;
    reg.credentials = [("anthropic", "claude"), ("openai", "codex")]
        .into_iter()
        .zip(keys)
        .map(|((provider, harness), key)| {
            let mut c = reg.credentials[0].clone();
            c.kind = aq_selection::CredentialKind::SubscriptionLogin;
            c.credential.provider = provider.into();
            c.credential.profile = serde_json::from_value(reference(harness)).unwrap();
            c.credential.revision = 3;
            c.allowed_node_ids = vec![node];
            c.secret_file = Some(key.to_owned());
            c
        })
        .collect();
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

fn config_with(mut table: Table, reg: &IntelligenceConfig, bodies: &[Definition]) -> String {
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

fn write_login(path: &Path, login: &str) {
    std::fs::write(path, login).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600)).unwrap();
}

#[tokio::test]
async fn cutover_restarts_from_records_with_the_same_admission_identities() {
    let (db, old, _) = setup(registry(None)).await;
    let node = Node::enroll(&db, &old, "cutover-node", "cutover").await;
    node.identify(&old).await;
    let vault = tempfile::tempdir().unwrap();
    let config_path = vault.path().join("config.toml");
    let claude_file = vault.path().join("claude-login");
    let codex_file = vault.path().join("codex-login");
    let codex_update = vault.path().join("codex-updated");
    let claude = "fixture-claude-login";
    let mut codex = json!({"auth_mode":"chatgpt","tokens":{
        "id_token":"i","access_token":"a","refresh_token":"r","account_id":"fixture-account"
    }});
    write_login(&claude_file, claude);
    write_login(&codex_file, &codex.to_string());
    codex["tokens"]["access_token"] = json!("updated");
    let codex = codex.to_string();
    write_login(&codex_update, &codex);
    let mut clean: Table = CLEAN.parse().unwrap();
    clean["intelligence"].as_table_mut().unwrap().insert(
        "material_store".into(),
        Toml::try_from(vault.path().join("material")).unwrap(),
    );
    let (reg, bodies) = fixture([&claude_file, &codex_file], node.identity.node_id);
    let legacy = config_with(clean.clone(), &reg, &bodies);
    std::fs::write(&config_path, &legacy).unwrap();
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
    let openai = &old_registry.credentials[1];
    assert_eq!(
        login_import::import(
            &old.store,
            &old_registry,
            LoginFile {
                credential: &aq_login_store::identity(&openai.profile),
                revision: openai.revision,
                source: &codex_update,
            },
            (old.clock)().timestamp_millis(),
        )
        .await
        .unwrap(),
        1
    );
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
    assert_eq!(std::fs::read_to_string(&config_path).unwrap(), legacy);
    let admin = aq_server::build_admin_router(first.clone());
    let (status, discovery) = call(&admin, "/api/v1/commands", None, Session::Owner).await;
    assert_eq!(status, StatusCode::OK, "{discovery}");
    for name in ["provider.add", "provider.login.import"] {
        assert!(
            discovery["commands"]
                .as_array()
                .unwrap()
                .iter()
                .any(|command| command["name"] == name),
            "{name} missing from owner command discovery"
        );
    }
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

    std::fs::write(&config_path, clean.to_string()).unwrap();
    let restarted = start().await.unwrap();
    assert_eq!(registry_revision().await.unwrap(), original_revision);
    for state in [&first, &restarted] {
        let registry = state.intelligence().unwrap();
        assert_eq!(registry.digest().unwrap(), old_registry.digest().unwrap());
        assert_eq!(registry.credentials, old_registry.credentials);
        for (index, expected) in [claude, codex.as_str()].into_iter().enumerate() {
            let credential = &registry.credentials[index];
            let source = aq_login_store::sources::newest_source(
                &pool,
                &registry,
                &credential.profile,
                credential.revision,
            )
            .await
            .unwrap();
            assert_eq!(source.is_some(), credential.provider == "openai");
            let material =
                aq_login_store::source_or_configured(&registry, index, source.as_ref()).unwrap();
            assert!(
                material.bytes() == expected.as_bytes(),
                "{}",
                credential.provider
            );
        }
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
