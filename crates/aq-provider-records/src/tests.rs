use super::*;
use aq_intelligence_config::IntelligenceConfig;
use aq_selection::{ArtifactRef, Digest, InstalledHarness};
use serde_json::{Value, json};
use uuid::Uuid;

fn reference(id: &str) -> Value {
    json!({"id": id, "version": "1", "digest": Digest::of(id.as_bytes())})
}
/// A docker-local composite adapter body of `harness`, as the worker writes it.
fn composite(harness: &str) -> String {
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
    body.to_string()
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
/// The startup configuration: `configured` harnesses, each with its adapter body.
struct Config {
    bodies: Vec<(ArtifactRef, String)>,
    harnesses: Vec<InstalledHarness>,
}
fn configured(harnesses: &[&str]) -> Config {
    let mut bodies = Vec::new();
    let mut entries = Vec::new();
    for name in harnesses {
        let h = aq_harness_catalog::catalog().harness(name).unwrap();
        let body = composite(name);
        let adapter: ArtifactRef = serde_json::from_value(
            json!({"id": h.adapter_id, "version": "1", "digest": Digest::of(body.as_bytes())}),
        )
        .unwrap();
        entries.push(entry(name, &adapter));
        bodies.push((adapter, body));
    }
    Config {
        bodies,
        harnesses: entries,
    }
}
impl Config {
    fn base(&self) -> Base<'_> {
        Base {
            definitions: self.bodies.iter().map(|(r, b)| (r, b.as_str())).collect(),
            harnesses: &self.harnesses,
            sources: &[],
        }
    }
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
fn record(n: u128, spec: Spec) -> Record {
    Record {
        id: Uuid::from_u128(n),
        sequence: n as u64,
        spec,
        enabled: true,
        imported_credential: None,
    }
}

#[test]
fn google_login_generates_the_antigravity_definitions_harness_and_source() {
    let config = configured(&["claude"]);
    let records = [record(1, spec("google", "antigravity_oauth_token"))];
    records[0].spec.validate(&Limits::default()).unwrap();
    let generated = generate(&records, &config.base()).unwrap();
    assert_eq!(generated.credentials.len(), 1);
    let [harness] = &generated.harnesses[..] else {
        panic!("one generated harness: {:?}", generated.harnesses);
    };
    assert_eq!(harness.harness, "antigravity");
    aq_selection::harness_catalog::validate_antigravity(harness).unwrap();
    assert_eq!(generated.definitions.len(), 3);
    for d in &generated.definitions[..2] {
        assert_eq!(d.artifact.digest, Digest::of(d.body.as_bytes()));
        assert_eq!(d.artifact.version, generated_version(&d.artifact.digest));
    }
    // The record's credential profile has its body too: an offer retains it.
    let profile = &generated.definitions[2];
    assert_eq!(profile.artifact, records[0].profile().unwrap());
    assert_eq!(profile.artifact.digest, Digest::of(profile.body.as_bytes()));
    let adapter: Value = serde_json::from_str(&generated.definitions[0].body).unwrap();
    let h = aq_harness_catalog::catalog()
        .harness("antigravity")
        .unwrap();
    assert_eq!(adapter["profile"], h.result_profile.as_str());
    assert_eq!(adapter["recipe"]["digest"], h.bundle_recipe.digest.as_str());
    assert_eq!(adapter["runtime"], reference("runtime-code"));
    let [source] = &generated.sources[..] else {
        panic!("one accounting source");
    };
    assert_eq!(
        (source.provider.as_str(), source.harness.as_str()),
        ("google", "antigravity")
    );
    let composed = compose(None, &records, &generated).unwrap().unwrap();
    assert_eq!(composed.revision, 1);
    let loaded = composed.load().unwrap();
    assert_eq!(loaded.credentials[0].provider, "google");
    assert_eq!(
        loaded.credentials[0].kind,
        aq_selection::CredentialKind::SubscriptionLogin
    );
    assert!(
        loaded.credentials[0].provisionable,
        "server delivery is configured; selection masks the missing head"
    );
    assert!(loaded.config.credentials[0].stored_login());
    assert!(loaded.fingerprints[0].is_some());
    assert!(composed.unobserved_harnesses().is_empty());
    // The inventory match: the worker's qualification finds the generated entry.
    assert_eq!(
        composed
            .installed_harnesses(std::slice::from_ref(&harness.qualification))
            .unwrap()[0]
            .harness,
        "antigravity"
    );
}

#[test]
fn every_catalog_harness_is_generated_and_a_configured_one_is_not_repeated() {
    let config = configured(&["codex"]);
    let records = [
        record(1, spec("anthropic", "claude_oauth_token")),
        record(2, spec("openai", "codex_chatgpt_auth")),
        record(3, spec("openai", "opencode_chatgpt_auth")),
        record(4, spec("google", "antigravity_oauth_token")),
    ];
    let generated = generate(&records, &config.base()).unwrap();
    let names: Vec<_> = generated
        .harnesses
        .iter()
        .map(|h| h.harness.as_str())
        .collect();
    assert_eq!(names, ["claude", "opencode", "antigravity"]);
    aq_selection::harness_catalog::validate_opencode(&generated.harnesses[1]).unwrap();
    for source in &generated.sources {
        if source.harness != "antigravity" {
            assert_eq!(source.parsers.len(), 1);
        }
    }
    let pairs: Vec<_> = (generated.sources.iter())
        .map(|s| (s.provider.as_str(), s.harness.as_str()))
        .collect();
    assert_eq!(
        pairs,
        [
            ("anthropic", "claude"),
            ("openai", "codex"),
            ("openai", "opencode"),
            ("google", "antigravity")
        ]
    );
    let composed = compose(None, &records, &generated).unwrap().unwrap();
    composed.validate().unwrap();
    for h in &generated.harnesses {
        let p = (aq_admission::DOCKER_LOCAL_PROFILES.iter())
            .find(|p| p.harness == h.harness)
            .unwrap();
        assert_eq!(h.adapter.id.as_str(), p.adapter);
        assert_eq!(h.cli_version, p.cli_version);
        let definition = generated
            .definitions
            .iter()
            .find(|d| d.artifact == h.adapter)
            .unwrap();
        let body: serde_json::Value = serde_json::from_str(&definition.body).unwrap();
        assert_eq!(body["profile"], p.profile);
        let (id, version, digest) = p.bundle_recipe;
        assert_eq!(body["recipe"]["id"], id);
        assert_eq!(body["recipe"]["version"], version);
        assert_eq!(body["recipe"]["digest"], digest);
    }
}

#[test]
fn changed_content_gets_a_new_version_and_the_same_content_the_same_one() {
    let records = [record(1, spec("google", "antigravity_oauth_token"))];
    let a = configured(&["claude"]);
    let first = generate(&records, &a.base()).unwrap();
    let again = generate(&records, &a.base()).unwrap();
    assert_eq!(first.definitions, again.definitions);
    let mut b = configured(&["claude"]);
    let mut body: Value = serde_json::from_str(&b.bodies[0].1).unwrap();
    body["runtime"] = reference("runtime-code-2");
    b.bodies[0].1 = body.to_string();
    b.bodies[0].0.digest = Digest::of(b.bodies[0].1.as_bytes());
    b.harnesses[0].adapter = b.bodies[0].0.clone();
    let changed = generate(&records, &b.base()).unwrap();
    // The record's profile (last) does not depend on the configuration.
    assert_eq!(first.definitions.last(), changed.definitions.last());
    for (old, new) in first.definitions[..2].iter().zip(&changed.definitions) {
        assert_eq!(old.artifact.id, new.artifact.id);
        assert_ne!(old.artifact.version, new.artifact.version);
        assert_ne!(old.body, new.body);
    }
}

#[test]
fn a_local_endpoint_needs_no_credential_file_and_is_provisionable() {
    let machine = Uuid::from_u128(7);
    let mut s = spec("ollama", NONE_KIND);
    s.machines = Machines::Only(vec![machine]);
    s.local_endpoints = vec![LocalEndpoint {
        machine,
        host: "127.0.0.1".into(),
        port: 11434,
    }];
    s.validate(&Limits::default()).unwrap();
    let records = [record(1, s.clone())];
    let config = configured(&["claude"]);
    let generated = generate(&records, &config.base()).unwrap();
    let composed = compose(None, &records, &generated).unwrap().unwrap();
    let loaded = composed.load().unwrap();
    assert!(loaded.credentials[0].provisionable);
    assert!(composed.credentials[0].allows(machine));
    assert!(!composed.credentials[0].allows(Uuid::from_u128(8)));
    // Adding preparation for an already installed endpoint preserves the
    // stored registry digest, even through a rollback to pre-endpoint code.
    let digest = loaded.digest().unwrap();
    let mut previous = composed.load().unwrap();
    previous.credentials[0].material_owner = None;
    assert_eq!(previous.digest().unwrap(), digest);
    assert!(loaded.fingerprints[0].is_none());
    let delivery = aq_selection::DeliveryCapability {
        adapter: serde_json::from_value(reference("worker-delivery")).unwrap(),
        version: 1,
    };
    let bindings = |node_id| {
        aq_intelligence_config::material::provisioning_bindings(
            &loaded,
            aq_intelligence_config::material::ProvisioningSnapshot {
                node_id,
                boot_id: Uuid::from_u128(13),
                delivery: &delivery,
                observed_at_ms: 1000,
                expires_at_ms: 3000,
                backend_kind: Some(aq_selection::BackendKind::DockerLocal),
            },
        )
    };
    assert!(bindings(Uuid::from_u128(8)).is_empty());
    let enabled = bindings(machine);
    assert_eq!(enabled.len(), 1);
    assert!(!enabled[0].available);
    assert_eq!(
        enabled[0].preparation.as_ref().unwrap().owner,
        *loaded.credentials[0].material_owner.as_ref().unwrap()
    );
    let mut file = s.clone();
    file.source_file = Some("/vault/ollama".into());
    assert!(file.validate(&Limits::default()).is_err());
    let mut public = s.clone();
    public.local_endpoints[0].host = "203.0.113.4".into();
    assert!(public.validate(&Limits::default()).is_err());
    let mut outside = s;
    outside.local_endpoints[0].machine = Uuid::from_u128(9);
    assert!(outside.validate(&Limits::default()).is_err());
}

#[test]
fn records_are_checked_against_the_catalog_and_limits() {
    let limits = Limits::default();
    assert!(
        spec("google", "codex_chatgpt_auth")
            .validate(&limits)
            .is_err()
    );
    assert!(spec("gemini", "api_key").validate(&limits).is_err());
    let mut relative = spec("anthropic", "claude_oauth_token");
    relative.source_file = Some("vault/claude".into());
    assert!(relative.validate(&limits).is_err());
    let mut many = spec("anthropic", "claude_oauth_token");
    many.machines = Machines::Only((1..=65).map(Uuid::from_u128).collect());
    assert!(matches!(many.validate(&limits), Err(Error::Limit(_))));
    let wire: Spec = serde_json::from_value(json!({"provider": "google",
        "credential_kind": "antigravity_oauth_token", "account_reference": "a",
        "endpoint_reference": "e", "machines": "all"}))
    .unwrap();
    assert_eq!(wire.machines, Machines::all());
    assert!(
        serde_json::from_value::<Spec>(json!({"provider": "google",
        "credential_kind": "antigravity_oauth_token", "account_reference": "a",
        "endpoint_reference": "e", "machines": "some"}))
        .is_err()
    );
}

#[test]
fn the_registry_bounds_hold_with_records() {
    let config = configured(&["claude"]);
    let records: Vec<_> = (1..=33)
        .map(|n| {
            let mut s = spec("anthropic", "claude_oauth_token");
            s.account_reference = format!("account-{n}");
            record(n, s)
        })
        .collect();
    let generated = generate(&records, &config.base()).unwrap();
    assert!(matches!(
        compose(Some(&IntelligenceConfig::default()), &records, &generated),
        Err(Error::Limit(_))
    ));
}

#[test]
fn a_record_profile_names_its_record() {
    let r = record(5, spec("google", "antigravity_oauth_token"));
    let profile = r.profile().unwrap();
    assert_eq!(Record::id_of_profile(profile.id.as_str()), Some(r.id));
    assert_eq!(Record::id_of_profile("owner-codex-subscription"), None);
}

#[test]
fn an_all_machine_local_record_only_admits_machines_with_an_address() {
    let inside = Uuid::from_u128(7);
    let outside = Uuid::from_u128(8);
    let mut local = spec("ollama", NONE_KIND);
    local.local_endpoints = vec![LocalEndpoint {
        machine: inside,
        host: "localhost".into(),
        port: 11434,
    }];
    local.validate(&Limits::default()).unwrap();
    let credential = record(1, local).credential().unwrap();
    assert!(credential.admits(inside, true));
    assert!(!credential.admits(outside, true));
}

#[test]
fn every_environment_runtime_pair_gets_its_own_qualification() {
    let mut config = configured(&["claude", "codex"]);
    // Two runtimes in the same environment. Having Claude in the first
    // runtime must not suppress its generation for the second runtime.
    let mut body: Value = serde_json::from_str(&config.bodies[1].1).unwrap();
    body["runtime"] = reference("second-runtime");
    config.bodies[1].1 = body.to_string();
    config.bodies[1].0.digest = Digest::of(config.bodies[1].1.as_bytes());
    config.harnesses[1].adapter = config.bodies[1].0.clone();
    let records = [
        record(1, spec("anthropic", "claude_oauth_token")),
        record(2, spec("google", "antigravity_oauth_token")),
    ];
    let generated = generate(&records, &config.base()).unwrap();
    assert_eq!(
        generated
            .harnesses
            .iter()
            .filter(|h| h.harness == "claude")
            .count(),
        1
    );
    let google: Vec<_> = generated
        .harnesses
        .iter()
        .filter(|h| h.harness == "antigravity")
        .collect();
    assert_eq!(google.len(), 2);
    assert_ne!(google[0].adapter.version, google[1].adapter.version);
    assert_ne!(
        google[0].qualification.version,
        google[1].qualification.version
    );
}

#[test]
fn codex_rollout_definitions_pin_the_updated_recipe_and_content_revision() {
    let config = configured(&["claude"]);
    let records = [record(1, spec("openai", "codex_chatgpt_auth"))];
    let generated = generate(&records, &config.base()).unwrap();
    let harness = generated
        .harnesses
        .iter()
        .find(|h| h.harness == "codex")
        .unwrap();
    assert_eq!(harness.cli_version, "0.177.3");
    let definition = generated
        .definitions
        .iter()
        .find(|d| d.artifact == harness.adapter)
        .unwrap();
    let mut body: Value = serde_json::from_str(&definition.body).unwrap();
    let codex = aq_harness_catalog::catalog().harness("codex").unwrap();
    assert_eq!(body["profile"], "codex-docker-local-result-local-v1");
    assert_eq!(
        body["recipe"],
        json!({
            "id": codex.bundle_recipe.id,
            "version": codex.bundle_recipe.version,
            "digest": codex.bundle_recipe.digest,
        })
    );
    assert_eq!(
        definition.artifact.version,
        generated_version(&Digest::of(definition.body.as_bytes()))
    );
    let historical: Value = serde_json::from_str(include_str!(
        "../../../protocol/harness-catalog-rollout/v1/image-definitions.json"
    ))
    .unwrap();
    let recipe = &historical["codex_recipe"];
    body["profile"] = json!("codex-0.166-docker-local-result-local-v1");
    body["recipe"] = json!({
        "id": recipe["id"],
        "version": recipe["version"],
        "digest": recipe["digest"],
    });
    let previous = Digest::of(body.to_string().as_bytes());
    assert_ne!(definition.artifact.version, generated_version(&previous));
}

#[test]
fn claude_rollout_definitions_pin_the_updated_recipe_and_content_revision() {
    let config = configured(&["codex"]);
    let records = [record(1, spec("anthropic", "claude_oauth_token"))];
    let generated = generate(&records, &config.base()).unwrap();
    let harness = generated
        .harnesses
        .iter()
        .find(|h| h.harness == "claude")
        .unwrap();
    assert_eq!(harness.cli_version, "2.1.357");
    let definition = generated
        .definitions
        .iter()
        .find(|d| d.artifact == harness.adapter)
        .unwrap();
    let mut body: Value = serde_json::from_str(&definition.body).unwrap();
    let claude = aq_harness_catalog::catalog().harness("claude").unwrap();
    assert_eq!(body["profile"], "claude-docker-local-result-local-v1");
    assert_eq!(
        body["recipe"],
        json!({
            "id": claude.bundle_recipe.id,
            "version": claude.bundle_recipe.version,
            "digest": claude.bundle_recipe.digest,
        })
    );
    assert_eq!(
        definition.artifact.version,
        generated_version(&Digest::of(definition.body.as_bytes()))
    );
    let historical: Value = serde_json::from_str(include_str!(
        "../../../protocol/harness-catalog-rollout/v2/bundle-definitions.json"
    ))
    .unwrap();
    let recipe = &historical["recipe"];
    // Keep the same IDs and recipe version, but require a new content revision.
    assert_eq!(recipe["id"], body["recipe"]["id"]);
    assert_eq!(recipe["version"], body["recipe"]["version"]);
    body["recipe"]["digest"] = recipe["digest"].clone();
    assert_ne!(
        definition.artifact.version,
        generated_version(&Digest::of(body.to_string().as_bytes()))
    );
}

#[test]
fn generated_antigravity_source_preserves_identity_and_accepts_reviewed_stream_usage() {
    use aq_accounting::wire::{Counter, Counters, UnknownReason};
    let config = configured(&["claude"]);
    let records = [record(1, spec("google", "antigravity_oauth_token"))];
    let generated = generate(&records, &config.base()).unwrap();
    let composed = compose(None, &records, &generated).unwrap().unwrap();
    let source = composed.accounting.source("google", "antigravity").unwrap();
    assert_eq!(
        json!(source.reference),
        json!({"id":"aq.accounting.source/google-antigravity","version":"1",
            "digest":"f89e4a0b032b861e0086118c7675affd4d7da0df1282e6d581947a994793bd20"})
    );
    let catalog = aq_harness_catalog::catalog()
        .harness("antigravity")
        .unwrap()
        .observation("google")
        .unwrap();
    assert_eq!(source.parsers.len(), 4);
    assert_eq!(json!(source.parsers[0].parser), json!(catalog.parser));
    assert_eq!(
        json!(source.parsers[1].parser),
        json!({
            "id":"antigravity-stream-json-1.5.25","version":"0.0.1-engine",
            "digest":"cbd26f21fec43be8c7c7c2f3035de9638507157f8150d8249c4556d0837d8121"
        })
    );
    assert_eq!(
        json!(source.parsers[2].parser),
        json!({
            "id":"antigravity-stream-json-1.5.25","version":"0.0.1-engine",
            "digest":"f4464b283dd789de787d8daea2dac782512f04295e318d680130c492516d8bef"
        })
    );
    assert_eq!(
        json!(source.parsers[3].parser),
        json!({
            "id":"antigravity-stream-json-1.5.25","version":"0.0.1-engine",
            "digest":"bf20a55a6586c2f4664b4caa450451c228881bab80736b036495da8c7a95001b"
        })
    );
    for authority in &source.parsers {
        assert_eq!(authority.category_claim, authority.parser);
        assert_eq!(authority.priority, 1);
        assert!(authority.complete_accounting_evidence.is_none());
    }
    assert_eq!(
        json!(source.layout.policy),
        json!({"id":"aq.accounting.layout/google-antigravity","version":"1",
            "digest":"089ca5cd165e16de3959a3dd0417a99eb27a888adfb41fac6980b7b0f1f7bed6"})
    );
    // Pinned CLI fixture F23. Reads are separate from input. Thinking is
    // already included in output and cannot exceed it.
    let mut usage = Counters {
        input: Counter::Known { value: 276 },
        output: Counter::Known { value: 56 },
        cache_read: Counter::Known { value: 1024 },
        cache_write: Counter::Unknown {
            reason: UnknownReason::Unsupported,
        },
        reasoning: Counter::Known { value: 50 },
    };
    source.layout.check_counters(&usage).unwrap();
    usage.reasoning = Counter::Known { value: 57 };
    assert_eq!(
        source.layout.check_counters(&usage),
        Err(aq_accounting::Error::Conflict)
    );

    // A configured owner policy must remain authoritative even if it omits the engine.
    let mut owner = composed.accounting.sources.clone();
    owner[0].parsers.truncate(1);
    let generated = generate(
        &records,
        &Base {
            sources: &owner,
            ..config.base()
        },
    )
    .unwrap();
    assert!(generated.sources.is_empty());
}

#[test]
fn native_terminal_is_additive_for_only_the_exact_selected_antigravity_installation() {
    let mut config = configured(&["claude", "codex"]);
    let mut body: Value = serde_json::from_str(&config.bodies[1].1).unwrap();
    body["runtime"] = reference("second-runtime");
    config.bodies[1].1 = body.to_string();
    config.bodies[1].0.digest = Digest::of(config.bodies[1].1.as_bytes());
    config.harnesses[1].adapter = config.bodies[1].0.clone();
    for kind in ["antigravity_oauth_token", "api_key"] {
        let records = [record(1, spec("google", kind))];
        let base = config.base();
        let original = generate(&records, &base).unwrap();
        assert_eq!(original.harnesses.len(), 2);
        let first = &original.harnesses[0];
        let prior = &original.harnesses[1];
        let pin = &prior.qualification;
        let with = |key: Option<&ArtifactRef>| {
            generate_with_native_terminal(&records, &base, key).unwrap()
        };
        for stale in [
            ArtifactRef {
                digest: first.qualification.digest.clone(),
                ..pin.clone()
            },
            ArtifactRef {
                version: first.qualification.version.clone(),
                ..pin.clone()
            },
            ArtifactRef {
                id: prior.adapter.id.clone(),
                ..pin.clone()
            },
            prior.adapter.clone(),
        ] {
            assert_eq!(with(Some(&stale)).definitions, original.definitions);
        }
        assert_eq!(with(None).definitions, original.definitions);
        let upgraded = with(Some(pin));
        assert_eq!(upgraded.harnesses.len(), 3);
        assert_eq!(upgraded.definitions.len(), original.definitions.len() + 2);
        assert!(
            original
                .definitions
                .iter()
                .all(|d| upgraded.definitions.contains(d))
        );
        let new = &upgraded.harnesses[2];
        let catalog = aq_harness_catalog::catalog()
            .harness("antigravity")
            .unwrap();
        let native = catalog.native_terminal_recipe.as_ref().unwrap();
        let body = |a: &ArtifactRef| -> Value {
            let d = upgraded
                .definitions
                .iter()
                .find(|d| &d.artifact == a)
                .unwrap();
            assert_eq!(Digest::of(d.body.as_bytes()), a.digest);
            assert_eq!(generated_version(&a.digest), a.version);
            serde_json::from_str(&d.body).unwrap()
        };
        let mut expected = body(&prior.adapter);
        expected["recipe"] = json!(native);
        assert_eq!(body(&new.adapter), expected);
        let mut qualification = body(pin);
        qualification["recipe"] = json!(native);
        qualification["adapter"] = json!(new.adapter);
        assert_eq!(body(&new.qualification), qualification);
        // Existing and upgraded workers receive only their exact installed adapter.
        let registry = compose(None, &records, &upgraded).unwrap().unwrap();
        for h in [first, prior, new] {
            let chosen = registry
                .installed_harnesses(std::slice::from_ref(&h.qualification))
                .unwrap();
            assert_eq!(chosen.len(), 1);
            assert_eq!(chosen[0].adapter, h.adapter);
        }
        // The new reference can't recursively opt itself in.
        assert_eq!(
            with(Some(&new.qualification)).definitions,
            original.definitions
        );
    }
}
