use super::*;

#[tokio::test]
async fn quota_unknown_is_not_zero() {
    let mut f = common::profiled::fixture().await;
    configure_accounts(&mut f, "unsupported");
    let pool = f.db.pool().await;
    sqlx::query("INSERT INTO users(id,email,role,issuer,subject,created_at) VALUES($1,'quota-viewer@localhost','viewer','dev','quota-viewer@localhost',now())")
        .bind(uuid::Uuid::new_v4()).execute(&pool).await.unwrap();
    let app = aq_server::build_admin_router(f.state.clone());
    let viewer_response = app
        .clone()
        .oneshot(
            Request::get("/api/v1/provider-usage")
                .header("x-aq-dev-email", "quota-viewer@localhost")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(viewer_response.status(), StatusCode::FORBIDDEN);
    let (status, body) = read(&app, "/api/v1/provider-usage").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let accounts = body["data"].as_array().unwrap();
    assert_eq!(accounts.len(), 1);
    let usage = &accounts[0];
    assert_eq!(usage["scope"], "provider_account");
    assert!(usage.get("antigravity_quota_pools").is_none());
    let window = &usage["windows"][0];
    assert_eq!(window["state"], "unknown");
    for field in ["used_percent", "used", "limit"] {
        assert!(window[field].is_null(), "{field}: {window}");
    }
    // QA SO-08: a just-observed unknown window is not already stale.
    let observed = &window["observation"];
    let at = |k: &str| chrono::DateTime::parse_from_rfc3339(observed[k].as_str().unwrap()).unwrap();
    assert_eq!(
        (at("fresh_until") - at("observed_at")).num_milliseconds(),
        5000,
        "{observed}"
    );
    assert!(!body.to_string().contains("private-search-canary"));
    let (_, other) = read(
        &app,
        &format!(
            "/api/v1/provider-usage?scope=project:{}",
            uuid::Uuid::new_v4()
        ),
    )
    .await;
    assert_eq!(body["data"], other["data"]);
    let (_, bootstrap) = read(&app, "/api/v1/bootstrap").await;
    assert!(
        bootstrap["data"]["capabilities"]
            .as_array()
            .unwrap()
            .iter()
            .any(|v| v["name"] == "provider.quota" && v["enabled"] == true)
    );
}

fn configure_accounts(f: &mut common::profiled::Fixture, provider: &str) {
    use aq_selection::{ArtifactRef, AuthorizedCredential, Text};
    use aq_server::intelligence::config::{CredentialConfig, IntelligenceConfig};
    use std::sync::Arc;
    let mut config = (*f.state.config).clone();
    let credential = AuthorizedCredential {
        kind: Default::default(),
        allowed_backends: aq_selection::default_allowed_backends(),
        profile: ArtifactRef {
            id: Text::new("profile").unwrap(),
            version: Text::new("1").unwrap(),
            digest: aq_admission::Digest::of(b"public"),
        },
        provider: provider.into(),
        account_reference: "account".into(),
        endpoint_reference: "private-search-canary".into(),
        revision: 1,
        enabled: true,
        provisionable: false,
        material_owner: None,
    };
    let mut second = credential.clone();
    second.profile.id = Text::new("other-profile").unwrap();
    let credentials = [credential, second]
        .into_iter()
        .map(|credential| CredentialConfig {
            kind: aq_selection::CredentialKind::ApiKey,
            allowed_backends: aq_selection::default_allowed_backends(),
            credential,
            allowed_node_ids: vec![],
            allow_enrolled_nodes: false,
            secret_file: None,
            delivery_mode: None,
            local_endpoint: false,
        })
        .collect();
    config.intelligence = Some(Arc::new(
        IntelligenceConfig {
            revision: 1,
            credentials,
            ..Default::default()
        }
        .load()
        .unwrap(),
    ));
    f.state.config = Arc::new(config);
}

#[tokio::test]
async fn antigravity_provider_usage_reports_remaining_by_pool_and_window() {
    use aq_server::dashboard_api::contract::{Envelope, ProviderUsage};
    use common::profiled::NOW;
    use serde_json::json;
    use std::sync::atomic::Ordering;

    let mut f = common::profiled::fixture().await;
    configure_accounts(&mut f, "google");
    let app = aq_server::build_admin_router(f.state.clone());
    let (_, body) = read(&app, "/api/v1/provider-usage").await;
    let pools = &body["data"][0]["antigravity_quota_pools"];
    assert_eq!(pools[1]["label"], "Claude and GPT models");
    assert!(pools[1]["weekly"]["remaining_percent"].is_null());

    let credential = &f.state.intelligence().unwrap().credentials[0];
    for (revision, (model, window, remaining)) in (1..).zip([
        ("gemini-4-neon-high", "weekly", 0.0),
        ("gemini-4-neon-low", "weekly", 72.0),
        ("gemini-4-neon-low", "five_hour", 53.0),
        ("claude-opus-5-5-high", "weekly", 12.5),
        ("claude-opus-5-5-high", "five_hour", 0.0),
    ]) {
        let response = app
            .clone()
            .oneshot(
                Request::post("/api/intelligence/observations")
                    .header("x-aq-dev-email", "owner@localhost")
                    .header("X-AQ-Request", "1")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        json!({
                            "operation_id": uuid::Uuid::new_v4(),
                            "expected_revision": revision,
                            "sequence": 1,
                            "scope": {
                                "credential_revision": credential.revision,
                                "provider": credential.provider,
                                "credential_profile": credential.profile,
                                "account_reference": credential.account_reference,
                                "endpoint_reference": credential.endpoint_reference,
                                "model": model,
                                "node_id": null
                            },
                            "state": "available",
                            "ttl_ms": 7_200_000,
                            "cooldown_ms": 0,
                            "antigravity_quota": {
                                "window": window, "remaining_percent": remaining,
                                "resets_at_ms": NOW + 4000
                            }
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK, "{model} {window}");
    }
    let (status, body) = read(&app, "/api/v1/provider-usage").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let envelope: Envelope<Vec<ProviderUsage>> = serde_json::from_value(body).unwrap();
    let [account] = &envelope.data[..] else {
        panic!("expected one quota account");
    };
    assert_eq!(account.provider_id, "google");
    assert_eq!(account.account_ref, "account");
    let [gemini, claude] = &account.antigravity_quota_pools[..] else {
        panic!("expected both Antigravity pools");
    };
    assert_eq!((&*gemini.id, &*gemini.label), ("gemini", "Gemini Models"));
    assert_eq!(
        (&*claude.id, &*claude.label),
        ("claude_and_gpt", "Claude and GPT models")
    );
    assert_eq!(gemini.weekly.remaining_percent, Some(72.0));
    assert_eq!(gemini.five_hour.remaining_percent, Some(53.0));
    assert_eq!(claude.weekly.remaining_percent, Some(12.5));
    assert_eq!(claude.five_hour.remaining_percent, Some(0.0));
    assert!(claude.five_hour.resets_at.is_some());
    assert!(claude.five_hour.observation.is_some());

    f.time.store((NOW + 4000) as i64, Ordering::SeqCst);
    let (status, body) = read(&app, "/api/v1/provider-usage").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(
        body["data"][0]["antigravity_quota_pools"][1]["five_hour"]["remaining_percent"].is_null()
    );
}
