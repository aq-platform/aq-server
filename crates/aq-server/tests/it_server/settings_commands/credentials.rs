//! S6: presence-only reads and a secret check across the entire settings catalog.
use super::{Fixture, NOW, assert_refusal, set};
use crate::common::supervisor::supervisor_token;
use aq_intelligence_config::IntelligenceConfig;
use aq_selection::CredentialKind::{ApiKey, SubscriptionLogin};
use axum::http::StatusCode;
use serde_json::{Value, json};
use std::{
    collections::BTreeSet, fs::OpenOptions, io::Write, os::unix::fs::OpenOptionsExt, path::Path,
    sync::Arc,
};
use uuid::Uuid;

const CREDENTIALS: &str = "global.credentials";
const LOGIN: &str = "global.credentials.subscription";
const MISSING: &str = "global.credentials.missing";

fn secret_file(path: &Path, contents: &str) {
    OpenOptions::new()
        .create_new(true)
        .write(true)
        .mode(0o600)
        .open(path)
        .unwrap()
        .write_all(contents.as_bytes())
        .unwrap();
}

async fn fixture(path: &Path) -> (Fixture, Vec<String>) {
    let login = format!("{}-{}", ["sk", "ant"].join("-"), Uuid::new_v4().simple());
    let api_key = format!("{}-{}", "sk", Uuid::new_v4().simple());
    let notify_token = Uuid::new_v4().simple().to_string();
    let webhook = format!("http://127.0.0.1:1/api/v10/webhooks/42/{notify_token}");
    let login_path = path.join("subscription");
    let api_path = path.join("key");
    secret_file(&login_path, &login);
    secret_file(&api_path, &api_key);
    let profile = |id, kind, version, file: &Path| {
        json!({
            "kind": kind,
            "credential": {
                "profile": {"id": id, "version": version, "digest": "a".repeat(64)},
                "provider": "anthropic", "account_reference": "test-account",
                "endpoint_reference": "test-endpoint", "enabled": true, "revision": 7,
                "provisionable": false,
            },
            "allowed_node_ids": [], "secret_file": file,
        })
    };
    let config: IntelligenceConfig = serde_json::from_value(json!({
        "revision": 11, "material_store": path,
        "credentials": [
            profile("subscription", SubscriptionLogin, "stable", &login_path),
            profile("api.key", ApiKey, "1", &api_path),
            profile("missing", ApiKey, "1", &path.join("absent")),
            profile("versioned", ApiKey, "1", &path.join("absent")),
            profile("versioned", ApiKey, "2", &path.join("absent")),
            profile(&"long".repeat(40), ApiKey, "1", &path.join("absent")),
        ],
    }))
    .unwrap();
    let registry = config.load().unwrap();
    let mut secrets = vec![login, api_key, notify_token, webhook.clone()];
    secrets.extend(registry.fingerprints.iter().flatten().cloned());
    secrets.extend([login_path, api_path].map(|path| path.into_os_string().into_string().unwrap()));
    let f = Fixture::with_config(|config| {
        config.intelligence = Some(Arc::new(registry));
        let notifications =
            aq_notifications::config::Loaded::fixture(1, "discord-owner", 1, &webhook);
        secrets.extend(notifications.endpoints["discord-owner"].fingerprint.clone());
        config.notifications = Some(Arc::new(notifications));
    })
    .await;
    (f, secrets)
}

#[tokio::test]
async fn credential_get_exposes_only_presence_and_state_and_refuses_set() {
    let dir = tempfile::tempdir().unwrap();
    let (f, _) = fixture(dir.path()).await;
    let global = supervisor_token(&f.state, &f.pool, None).await;
    let mut expected = json!({
        "key": LOGIN, "revision": "7", "present": true,
        "state": {
            "id": "subscription", "kind": "subscription-login", "configured_version": "stable",
            "registry_revision": "7", "needs_reload": false, "last_validated_at_ms": null,
        },
    });
    assert_eq!(f.get(None, LOGIN).await, expected);
    assert_eq!(f.get(None, MISSING).await["present"], false);
    assert_eq!(
        f.get(None, "global.credentials.api%2ekey").await["state"]["id"],
        "api.key"
    );
    assert_refusal(
        f.command(
            None,
            "get",
            json!({"params":{"key":"global.credentials.unknown"}}),
        )
        .await,
        StatusCode::NOT_FOUND,
        "unknown_setting",
    );

    let registry = f.state.config.intelligence.as_deref().unwrap();
    let credential = &registry.credentials[0];
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("http://{}", listener.local_addr().unwrap());
    let probe = tokio::spawn(async move {
        let app = axum::Router::new().route("/", axum::routing::get(|| async { StatusCode::OK }));
        axum::serve(listener, app).await.unwrap();
    });
    aq_login_store::rotation::probe::with_endpoint(
        endpoint,
        aq_login_store::rotation::reload(
            &f.pool,
            registry,
            (
                &aq_login_store::identity(&credential.profile),
                credential.revision,
            ),
            NOW,
        ),
    )
    .await
    .unwrap();
    probe.abort();
    expected["state"]["last_validated_at_ms"] = json!(NOW);
    assert_eq!(f.get(Some(&global), LOGIN).await, expected);

    assert!(
        aq_login_store::rotation::mark_needs_reload(
            &f.pool,
            registry,
            &credential.profile,
            credential.revision,
            (aq_login_store::rotation::Rejection::InvalidGrant, None),
            NOW + 1,
        )
        .await
        .unwrap()
    );
    expected["state"]["needs_reload"] = json!(true);
    for token in [None, Some(global.as_str())] {
        assert_eq!(f.get(token, LOGIN).await, expected);
        let refused = assert_refusal(
            f.command(
                token,
                "set",
                set(LOGIN, json!("example"), &json!("7"), "Refuse"),
            )
            .await,
            StatusCode::FORBIDDEN,
            "secret_setting",
        );
        assert_eq!(refused["key"], LOGIN);
        assert_eq!(refused["use"], "provider.credential.reload");
    }
}

fn omit_numeric_fields(value: &mut Value) {
    match value {
        Value::Object(fields) => {
            fields.retain(|_, value| !value.is_number());
            fields.values_mut().for_each(omit_numeric_fields);
        }
        Value::Array(values) => values.iter_mut().for_each(omit_numeric_fields),
        _ => {}
    }
}

fn clean(answer: &Value, secrets: &[String]) -> bool {
    let wire = answer.to_string();
    if secrets.iter().any(|secret| wire.contains(secret)) {
        return false;
    }
    // The log redactor treats token counts as credential assignments. Check
    // the entire answer for fixture secrets before filtering numeric metadata.
    let mut metadata = answer.clone();
    omit_numeric_fields(&mut metadata);
    let mut text = metadata.to_string();
    if let Some(count) = answer
        .pointer("/parsed/limits/max_output_tokens")
        .and_then(Value::as_u64)
    {
        text = text.replace(
            &format!("- max_output_tokens: {count}\\n"),
            &format!("- max_output_count: {count}\\n"),
        );
    }
    aq_delivery::github::redact_credentials(&text) == text
        && aq_notifications::escalation::redact_webhooks(&text) == text
}

#[tokio::test]
async fn every_listed_setting_get_is_free_of_credential_bytes() {
    let dir = tempfile::tempdir().unwrap();
    let (f, secrets) = fixture(dir.path()).await;
    let global = supervisor_token(&f.state, &f.pool, None).await;
    let node = f.node("settings-pc").await;
    let project = f.project("standard-high").await;
    let workspace: String = sqlx::query_scalar(
        "SELECT binding->>'graph_workspace_id' FROM project_execution_bindings WHERE project_id=$1",
    )
    .bind(project)
    .fetch_one(&f.pool)
    .await
    .unwrap();
    let route = format!("global.notifications.routes.{}", Uuid::new_v4());
    let (status, _) = f
        .command(
            None,
            "set",
            set(
                &route,
                f.route(&workspace, project),
                &json!("0"),
                "Add route",
            ),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    // A leak anywhere in a response, including nested metadata, fails the check.
    for secret in &secrets {
        assert!(!clean(&json!({"metadata": [{"leak": secret}]}), &secrets));
    }
    for token in [None, Some(global.as_str())] {
        let mut keys = BTreeSet::new();
        let mut credentials = BTreeSet::new();
        let mut after = Value::Null;
        loop {
            let mut params = json!({"depth":"fields","limit":64});
            if !after.is_null() {
                params["after"] = after;
            }
            let (status, page) = f.command(token, "list", json!({"params":params})).await;
            assert_eq!(status, StatusCode::OK);
            assert!(
                clean(&page, &secrets),
                "settings.list leaked credential data"
            );
            for entry in page["entries"].as_array().unwrap() {
                let key = entry["key"].as_str().unwrap();
                assert!(keys.insert(key.to_owned()), "listed {key} twice");
                let (status, answer) = f.command(token, "get", json!({"params":{"key":key}})).await;
                assert!(clean(&answer, &secrets), "{key} leaked credential data");
                if entry["kind"] == "collection" {
                    assert_eq!(status, StatusCode::NOT_FOUND, "{key}");
                    assert_eq!(answer["code"], "unknown_setting", "{key}");
                } else {
                    assert_eq!(status, StatusCode::OK, "{key}");
                    assert_eq!(answer["key"], key);
                    if entry["class"] == "secret" {
                        assert_eq!(entry["access"], json!({"read":true,"write":false}));
                        assert_eq!(entry["revision"], answer["revision"]);
                        let state = &answer["state"];
                        assert!(credentials.insert((
                            state["id"].as_str().unwrap().to_owned(),
                            state["configured_version"].as_str().unwrap().to_owned(),
                        )));
                    }
                }
            }
            after = page["next_after"].clone();
            if after.is_null() {
                break;
            }
        }
        for key in [
            LOGIN,
            super::LEVEL,
            super::JOURNAL,
            "global.supervisor_limits.digest_interval_ms",
            "global.swarm.active_mode",
            "global.providers.providers",
            "global.workers.machines.settings-pc",
            &format!("global.workers.nodes.{node}.max_agents"),
            &format!("{route}.endpoint_key"),
        ] {
            assert!(keys.contains(key), "fixture did not exercise {key}");
        }
        let configured = &f.state.config.intelligence.as_ref().unwrap().credentials;
        let expected = configured
            .iter()
            .map(|c| {
                (
                    c.profile.id.as_str().to_owned(),
                    c.profile.version.as_str().to_owned(),
                )
            })
            .collect();
        assert_eq!(credentials, expected);
    }
}

#[tokio::test]
async fn project_supervisor_cannot_list_read_or_set_credential_keys() {
    let dir = tempfile::tempdir().unwrap();
    let (f, _) = fixture(dir.path()).await;
    let project = f.project("standard-high").await;
    let scoped = supervisor_token(&f.state, &f.pool, Some(project)).await;
    for prefix in ["", CREDENTIALS, LOGIN] {
        let (status, page) = f
            .command(
                Some(&scoped),
                "list",
                json!({"params":{"prefix":prefix,"depth":"fields"}}),
            )
            .await;
        assert_eq!(status, StatusCode::OK);
        assert!(
            page["entries"]
                .as_array()
                .unwrap()
                .iter()
                .all(|entry| { !aq_settings::under(entry["key"].as_str().unwrap(), CREDENTIALS) })
        );
    }
    for key in [LOGIN, MISSING, "global.credentials.unknown"] {
        for (command, payload) in [
            ("get", json!({"params":{"key":key}})),
            ("set", set(key, Value::Null, &json!("7"), "Refuse")),
        ] {
            let refused = assert_refusal(
                f.command(Some(&scoped), command, payload).await,
                StatusCode::FORBIDDEN,
                "setting_forbidden",
            );
            assert_eq!(refused["needs"], "global_supervisor");
        }
    }
}
