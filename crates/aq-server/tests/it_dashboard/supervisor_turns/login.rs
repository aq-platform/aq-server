//! Session-authenticated login routes share the manual-session versioned store.
use super::*;
use aq_intelligence_config::{CredentialConfig, IntelligenceConfig, MaterialDeliveryMode};
use aq_selection::{AuthorizedCredential, CredentialKind};
use aq_server::agent_access::supervisor_conversation::reply;
use std::os::unix::fs::PermissionsExt;

fn login(now: i64) -> Vec<u8> {
    json!({
        "auth_mode": "chatgpt",
        "last_refresh": Utc.timestamp_millis_opt(now).unwrap().to_rfc3339(),
        "tokens": {
            "id_token": Uuid::new_v4().to_string(),
            "access_token": Uuid::new_v4().to_string(),
            "refresh_token": Uuid::new_v4().to_string(),
            "account_id": "fixture"
        }
    })
    .to_string()
    .into_bytes()
}

async fn post(
    f: &Fixture,
    path: &str,
    token: Option<&str>,
    bytes: &[u8],
) -> (StatusCode, Option<String>, Vec<u8>) {
    let mut request = Request::post(path).header("content-type", "application/octet-stream");
    if let Some(token) = token {
        request = request.header("authorization", format!("Bearer {token}"));
    }
    let response = aq_server::build_worker_router(f.state.clone())
        .oneshot(request.body(Body::from(bytes.to_vec())).unwrap())
        .await
        .unwrap();
    let version = response
        .headers()
        .get("aq-material-version")
        .map(|v| v.to_str().unwrap().to_owned());
    let status = response.status();
    let body = response.into_body().collect().await.unwrap().to_bytes();
    (status, version, body.to_vec())
}

#[tokio::test]
async fn session_login_leases_writes_back_and_refuses_a_stale_base_or_missing_credential() {
    let mut f = Fixture::new(aq_server::STATE_FORMAT_VERSION).await;
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("login");
    let initial = login(1_000_000);
    std::fs::write(&path, &initial).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
    let registry = IntelligenceConfig {
        revision: 1,
        accounting: Default::default(),
        material_store: Some(directory.path().join("store")),
        credentials: vec![CredentialConfig {
            kind: CredentialKind::SubscriptionLogin,
            allowed_backends: aq_selection::default_allowed_backends(),
            credential: AuthorizedCredential {
                kind: Default::default(),
                profile: crate::common::profiled::artifact("supervisor-login", b"profile"),
                provider: "openai".into(),
                account_reference: "fixture".into(),
                endpoint_reference: "default".into(),
                revision: 1,
                enabled: true,
                provisionable: false,
                material_owner: None,
                allowed_backends: aq_selection::default_allowed_backends(),
            },
            allowed_node_ids: vec![],
            allow_enrolled_nodes: true,
            secret_file: Some(path),
            delivery_mode: Some(MaterialDeliveryMode::ServerMaterialV1),
            local_endpoint: false,
        }],
        qualified_harnesses: vec![],
    }
    .load()
    .unwrap();
    let mut config = (*f.state.config).clone();
    config.intelligence = Some(Arc::new(registry));
    f.state.config = Arc::new(config);
    let installed = aq_server::build_admin_router(f.state.clone())
        .oneshot(
            Request::post("/api/intelligence/register")
                .header("content-type", "application/json")
                .header("x-aq-dev-email", "owner@localhost")
                .header("x-aq-request", "1")
                .body(Body::from("{}"))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(installed.status(), StatusCode::OK);
    sqlx::query(
        "UPDATE supervisor_controls SET enabled=true,approved_by=$2,profile=$3 WHERE conversation_id=$1",
    )
    .bind(f.conversation)
    .bind(f.user.id)
    .bind(json!({"harness":"codex","provider":"openai","model":"gpt-6","reasoning":"high"}))
    .execute(&f.pool)
    .await
    .unwrap();
    let instance = Uuid::new_v4();
    sqlx::query("INSERT INTO supervisor_sessions(conversation_id,instance_id,phase,harness,provider,model,reasoning,cli_session_id,started_at_ms,heartbeat_at_ms) VALUES($1,$2,'running','codex','openai','gpt-6','high',$3,1000000,1000000)")
        .bind(f.conversation).bind(instance).bind(Uuid::new_v4().to_string()).execute(&f.pool).await.unwrap();
    let token =
        reply::issue_session_credential(&f.pool, f.conversation, instance, 60_000, 1_000_000)
            .await
            .unwrap();
    let lease = "/v1/supervisor/login";
    let refresh = "/v1/supervisor/login/refresh?base_version=0";
    let newest = login(1_000_005);
    for (route, bytes) in [(lease, &[][..]), (refresh, newest.as_slice())] {
        assert_eq!(
            post(&f, route, None, bytes).await.0,
            StatusCode::UNAUTHORIZED
        );
        let unknown = Uuid::new_v4().to_string();
        assert_eq!(
            post(&f, route, Some(&unknown), bytes).await.0,
            StatusCode::UNAUTHORIZED
        );
    }
    assert_eq!(
        post(&f, lease, Some(&token), b"").await,
        (StatusCode::OK, Some("0".into()), initial)
    );
    let (status, _, body) = post(&f, refresh, Some(&token), &newest).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        serde_json::from_slice::<Value>(&body).unwrap(),
        json!({"accepted":true,"version":1,"replayed":false})
    );
    let stale = login(1_000_010);
    let (status, _, body) = post(&f, refresh, Some(&token), &stale).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(
        serde_json::from_slice::<Value>(&body).unwrap(),
        json!({"accepted":false,"version":1,"replayed":false})
    );
    assert_eq!(
        post(&f, lease, Some(&token), b"").await,
        (StatusCode::OK, Some("1".into()), newest)
    );
}
