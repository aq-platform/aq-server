//! Actual private file observations with a synthetic sealed selection. No lease
//! persistence or grant authority follows from this component helper.
use crate::common;
use aq_server::{
    intelligence::config::{CredentialConfig, IntelligenceConfig, MaterialDeliveryMode},
    profiled_execution::material::{self, MaterialError},
};
use common::profiled::{NOW, fixture};
use std::os::unix::fs::PermissionsExt;
use uuid::Uuid;
fn material_config(
    f: &common::profiled::Fixture,
    path: &std::path::Path,
    kind: aq_selection::CredentialKind,
    allowed_backends: Vec<aq_selection::BackendKind>,
) -> IntelligenceConfig {
    let choice = &f.selection.choice;
    IntelligenceConfig {
        accounting: Default::default(),
        material_store: None,
        revision: 1,
        credentials: vec![CredentialConfig {
            kind,
            allowed_backends,
            credential: aq_selection::AuthorizedCredential {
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
#[tokio::test]
async fn selected_account_node_and_current_private_bytes_are_required() {
    let f = fixture().await;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("credential");
    std::fs::write(&path, b"synthetic private material").unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
    let registry = material_config(
        &f,
        &path,
        Default::default(),
        aq_selection::default_allowed_backends(),
    )
    .load()
    .unwrap();
    let lease = material::issue_for_selection(
        &registry,
        &f.selection,
        &f.profiled.offer.binding,
        Uuid::new_v4(),
        NOW,
        NOW + 1000,
        None,
    )
    .unwrap();
    assert_eq!(lease.material_bytes, 26);
    assert_eq!(
        lease.material_digest,
        aq_admission::Digest::of(b"synthetic private material")
    );
    let mut other = f.selection.clone();
    other.choice.account_reference = "different-account".into();
    assert!(matches!(
        material::issue_for_selection(
            &registry,
            &other,
            &f.profiled.offer.binding,
            Uuid::new_v4(),
            NOW,
            NOW + 1000,
            None
        ),
        Err(MaterialError::Scope)
    ));
    let mut other = f.selection.clone();
    other.target = aq_selection::ExecutionTarget::Worker {
        node_id: Uuid::new_v4(),
        boot_id: f.node.boot_id,
    };
    assert!(matches!(
        material::issue_for_selection(
            &registry,
            &other,
            &f.profiled.offer.binding,
            Uuid::new_v4(),
            NOW,
            NOW + 1000,
            None
        ),
        Err(MaterialError::Scope)
    ));
    std::fs::write(&path, b"rotated bytes").unwrap();
    assert!(matches!(
        material::issue_for_selection(
            &registry,
            &f.selection,
            &f.profiled.offer.binding,
            Uuid::new_v4(),
            NOW,
            NOW + 1000,
            None
        ),
        Err(MaterialError::Changed)
    ));
}

#[tokio::test]
async fn restricted_backend_cannot_issue_material_lease() {
    use aq_selection::{BackendKind, CredentialKind};
    let f = fixture().await;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("credential");
    std::fs::write(&path, b"synthetic").unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
    for kind in [CredentialKind::ApiKey, CredentialKind::SubscriptionLogin] {
        let registry = material_config(&f, &path, kind, vec![BackendKind::DockerLocal])
            .load()
            .unwrap();
        for backend in [
            None,
            Some(BackendKind::Boat),
            Some(BackendKind::CloudflareContainers),
        ] {
            assert!(matches!(
                material::issue_for_selection(
                    &registry,
                    &f.selection,
                    &f.profiled.offer.binding,
                    Uuid::new_v4(),
                    NOW,
                    NOW + 1000,
                    backend
                ),
                Err(MaterialError::Scope)
            ));
        }
        assert!(
            material::issue_for_selection(
                &registry,
                &f.selection,
                &f.profiled.offer.binding,
                Uuid::new_v4(),
                NOW,
                NOW + 1000,
                Some(BackendKind::DockerLocal)
            )
            .is_ok()
        );
    }
}

#[tokio::test]
async fn opencode_login_issuance_requires_the_openai_subscription_route_and_version_store() {
    use aq_selection::{BackendKind, CredentialKind};
    use serde_json::json;

    let mut f = fixture().await;
    f.selection.choice.harness = "opencode".into();
    f.selection.choice.provider = "openai".into();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("auth.json");
    let mut login = json!({"openai": {
        "type": "oauth", "access": "fixture-access", "refresh": "fixture-refresh",
        "accountId": "fixture-account", "expires": NOW + 10_000,
    }});
    std::fs::write(&path, login.to_string()).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
    let issue = |config: IntelligenceConfig, fixture: &common::profiled::Fixture| {
        material::issue_for_selection(
            &config.load().unwrap(),
            &fixture.selection,
            &fixture.profiled.offer.binding,
            Uuid::new_v4(),
            NOW,
            NOW + 1000,
            Some(BackendKind::DockerLocal),
        )
    };
    let config = |fixture: &common::profiled::Fixture, kind| {
        let mut config = material_config(fixture, &path, kind, vec![BackendKind::DockerLocal]);
        config.material_store = Some(dir.path().join("store"));
        config
    };
    let subscription = CredentialKind::SubscriptionLogin;
    let lease = issue(config(&f, subscription), &f).unwrap();
    assert_eq!(lease.schema_version, 1);
    assert_eq!(lease.provider.as_str(), "openai");
    assert_eq!(
        lease.material_digest,
        aq_admission::Digest::of(login.to_string().as_bytes())
    );

    let mut unversioned = config(&f, subscription);
    unversioned.material_store = None;
    assert!(matches!(issue(unversioned, &f), Err(MaterialError::Scope)));
    for (provider, kind) in [
        ("openai", CredentialKind::ApiKey),
        ("ollama", CredentialKind::ApiKey),
        ("ollama", subscription),
    ] {
        f.selection.choice.provider = provider.into();
        assert!(matches!(
            issue(config(&f, kind), &f),
            Err(MaterialError::Scope)
        ));
    }

    f.selection.choice.provider = "openai".into();
    login["openai"].as_object_mut().unwrap().remove("accountId");
    std::fs::write(&path, login.to_string()).unwrap();
    assert!(matches!(
        issue(config(&f, subscription), &f),
        Err(MaterialError::Scope)
    ));
}
#[tokio::test]
async fn antigravity_login_issuance_requires_google_refreshable_login_and_version_store() {
    use aq_selection::{BackendKind, CredentialKind};
    use serde_json::json;

    let mut f = fixture().await;
    f.selection.choice.harness = "antigravity".into();
    f.selection.choice.provider = "google".into();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("auth.json");
    let mut login = json!({"token": {
        "access_token": "access", "token_type": "Bearer", "refresh_token": "refresh",
        "expiry": "2026-12-10T04:00:00+00:00", "expires_in": 3599,
    }, "auth_method": "consumer", "id_token_email": "owner@example.com"});
    std::fs::write(&path, login.to_string()).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
    let issue = |config: IntelligenceConfig, fixture: &common::profiled::Fixture| {
        material::issue_for_selection(
            &config.load().unwrap(),
            &fixture.selection,
            &fixture.profiled.offer.binding,
            Uuid::new_v4(),
            NOW,
            NOW + 1000,
            Some(BackendKind::DockerLocal),
        )
    };
    let config = |fixture: &common::profiled::Fixture, kind| {
        let mut config = material_config(fixture, &path, kind, vec![BackendKind::DockerLocal]);
        config.material_store = Some(dir.path().join("store"));
        config
    };
    let subscription = CredentialKind::SubscriptionLogin;
    let lease = issue(config(&f, subscription), &f).unwrap();
    assert_eq!(lease.schema_version, 1);
    assert_eq!(lease.provider.as_str(), "google");
    assert_eq!(
        lease.material_digest,
        aq_admission::Digest::of(login.to_string().as_bytes())
    );

    // API-key bytes remain opaque and do not require a version store.
    let mut api_key = config(&f, CredentialKind::ApiKey);
    api_key.material_store = None;
    assert!(issue(api_key, &f).is_ok());
    let mut unversioned = config(&f, subscription);
    unversioned.material_store = None;
    assert!(matches!(issue(unversioned, &f), Err(MaterialError::Scope)));
    for (provider, kind) in [
        ("openai", subscription),
        ("ollama", CredentialKind::ApiKey),
        ("ollama", subscription),
    ] {
        f.selection.choice.provider = provider.into();
        assert!(matches!(
            issue(config(&f, kind), &f),
            Err(MaterialError::Scope)
        ));
    }

    f.selection.choice.provider = "google".into();
    login["token"]
        .as_object_mut()
        .unwrap()
        .remove("refresh_token");
    std::fs::write(&path, login.to_string()).unwrap();
    assert!(matches!(
        issue(config(&f, subscription), &f),
        Err(MaterialError::Scope)
    ));
}

#[tokio::test]
async fn opencode_ollama_installs_only_a_bound_empty_local_store() {
    let mut f = fixture().await;
    f.selection.choice.harness = "opencode".into();
    f.selection.choice.provider = "ollama".into();
    f.selection.choice.credential_profile = aq_admission::ArtifactRef {
        id: aq_admission::Text::new("aq.provider-record/00000000-0000-0000-0000-000000000007")
            .unwrap(),
        version: aq_admission::Text::new("1").unwrap(),
        digest: aq_admission::Digest::of(b"endpoint"),
    };
    let mut cfg = material_config(
        &f,
        std::path::Path::new("/unused"),
        Default::default(),
        aq_selection::default_allowed_backends(),
    );
    let endpoint = &mut cfg.credentials[0];
    endpoint.local_endpoint = true;
    endpoint.secret_file = None;
    endpoint.delivery_mode = None;
    let registry = cfg.load().unwrap();
    let issue = |registry: &aq_intelligence_config::LoadedRegistry| {
        material::issue_for_selection(
            registry,
            &f.selection,
            &f.profiled.offer.binding,
            Uuid::new_v4(),
            NOW,
            NOW + 1000,
            None,
        )
    };
    let lease = issue(&registry).unwrap();
    assert_eq!(lease.purpose.as_str(), "local-endpoint");
    let read = |lease: &aq_admission::MaterialLease| {
        material::read_for_lease(&registry, lease, f.node.node_id)
    };
    assert_eq!(read(&lease).unwrap().bytes(), b"{}");
    let mut invalid = lease.clone();
    invalid.purpose = aq_admission::Label::new("model-authentication").unwrap();
    assert!(matches!(read(&invalid), Err(MaterialError::Scope)));
    let mut absent = cfg.clone();
    absent.credentials[0].allowed_node_ids.clear();
    assert!(matches!(
        issue(&absent.load().unwrap()),
        Err(MaterialError::Scope)
    ));
    let mut disabled = cfg;
    disabled.credentials[0].credential.enabled = false;
    assert!(matches!(
        issue(&disabled.load().unwrap()),
        Err(MaterialError::Scope)
    ));
}
