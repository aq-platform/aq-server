use super::*;
use aq_delivery::repository_onboarding::app::{PROFILE, refresh};
use std::{fs, os::unix::fs::PermissionsExt};

pub(super) async fn configured() -> Onboarding {
    use rsa::pkcs1::{EncodeRsaPrivateKey, LineEnding};
    let mut o = onboarding().await;
    let dir = o._dir.path();
    let key = dir.join("app.pem");
    let grants = dir.join("grants");
    fs::create_dir(&grants).unwrap();
    fs::set_permissions(&grants, fs::Permissions::from_mode(0o700)).unwrap();
    fs::create_dir(dir.join("requests")).unwrap();
    fs::create_dir(dir.join("receipts")).unwrap();
    let rsa = rsa::RsaPrivateKey::new(&mut rand::thread_rng(), 2048).unwrap();
    fs::write(&key, rsa.to_pkcs1_pem(LineEnding::LF).unwrap().as_bytes()).unwrap();
    let cfg = Arc::make_mut(&mut o.state.config);
    cfg.onboarding.as_mut().unwrap().github_app_token_dir = Some(grants);
    cfg.host_control = Some(toml::from_str(&format!("spool_dir={dir:?}")).unwrap());
    cfg.delivery = Some(
        toml::from_str(&format!(
            r#"[github]
app_id=4242
private_key_file={key:?}
api_base={api:?}
[[github.installations]]
owner="acme"
installation_id=42
"#,
            api = o.api_base
        ))
        .unwrap(),
    );
    o.app = aq_server::build_admin_router(o.state.clone());
    o
}

fn with_app(mut body: Value) -> Value {
    body["credential_profile"] = json!(PROFILE);
    body["transport"] = json!("https");
    body.as_object_mut()
        .unwrap()
        .remove("creation_credential_profile");
    body
}

async fn rotate(o: &Onboarding) {
    let cfg = &o.state.config;
    refresh(
        &o.env.pool,
        cfg.onboarding.as_ref().unwrap(),
        cfg.delivery.as_ref().unwrap().github.as_ref(),
    )
    .await
    .unwrap()
}

#[tokio::test]
async fn private_grant_rotates_on_the_current_binding_and_retires_on_deletion() {
    let o = configured().await;
    let body = with_app(request(&o, Uuid::new_v4()));
    let delegated = aq_supervisor_control::read::DelegatedSupervisor {
        actor_id: Uuid::new_v4(),
        project_id: None,
    };
    let supervisor = aq_supervisor_control::read::DELEGATED_SUPERVISOR
        .scope(delegated, onboard(&o, body.clone()))
        .await;
    assert_eq!(supervisor.0, StatusCode::FORBIDDEN);
    let mut other = body.clone();
    other["github"]["owner"] = json!("other");
    assert_eq!(onboard(&o, other).await.0, StatusCode::BAD_REQUEST);
    assert_eq!(rows(&o).await, 0);
    let (status, reply) = onboard(&o, body.clone()).await;
    assert_eq!(status, StatusCode::OK, "{reply}");
    assert_eq!(reply["disposition"], "bound", "{reply}");
    assert_eq!(onboard(&o, body).await.1, reply);
    let saved: Value = sqlx::query_scalar("SELECT state FROM repository_onboardings")
        .fetch_one(&o.env.pool)
        .await
        .unwrap();
    assert_eq!(saved["github_repository_id"], 741);
    for value in [reply, saved] {
        assert!(!value.to_string().contains(APP_TOKEN));
        assert!(!value.to_string().contains("synthetic-git-grant"));
    }
    {
        let f = o.fake.lock().unwrap();
        assert_eq!(f.registers.len(), 1);
        assert_eq!(f.registers[0]["credential_profile"], PROFILE);
        assert_eq!(
            f.registers[0]["remote_url"],
            "https://github.com/acme/widgets.git"
        );
        assert!(
            f.metadata_auth
                .iter()
                .all(|v| v == &Some(format!("Bearer {APP_TOKEN}")))
        );
    }
    let file = fs::read_dir(o._dir.path().join("grants"))
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    assert_eq!(
        fs::metadata(&file).unwrap().permissions().mode() & 0o777,
        0o600
    );
    fs::remove_file(&file).unwrap();
    rotate(&o).await;
    let token: Value = serde_json::from_slice(&fs::read(&file).unwrap()).unwrap();
    assert_eq!(token["token"], "synthetic-git-grant");
    assert_eq!(token["repository_id"], Uuid::from_u128(2).to_string());
    sqlx::query("UPDATE project_execution_bindings SET deleted='{}' WHERE project_id=$1")
        .bind(Uuid::from_u128(1))
        .execute(&o.env.pool)
        .await
        .unwrap();
    rotate(&o).await;
    assert!(!file.exists());
    rotate(&o).await;
    assert!(!file.exists());
}

#[tokio::test]
async fn private_create_uses_exact_host_receipt_seeds_once_and_replays() {
    let o = configured().await;
    create::arrange(
        &o,
        Creation {
            created: true,
            ..Default::default()
        },
    );
    let op = Uuid::new_v4();
    let body = with_app(create::create_request(&o, op));
    let mut public = body.clone();
    public["private"] = false.into();
    assert_eq!(create::create(&o, public).await.0, StatusCode::BAD_REQUEST);
    assert_eq!(
        call(
            &o.app,
            "/api/repositories/create",
            Some(body.clone()),
            "viewer@localhost"
        )
        .await
        .0,
        StatusCode::FORBIDDEN
    );
    assert_eq!(rows(&o).await, 0);
    let path = o
        ._dir
        .path()
        .join("receipts")
        .join(format!("{op}.private-repo"));
    let receipt = json!({"request":{"operation_id":op,"name":"widgets","owner":"acme","expires":123},"repository_id":741});
    fs::write(&path, serde_json::to_vec(&receipt).unwrap()).unwrap();
    let (status, reply) = create::create(&o, body.clone()).await;
    assert_eq!(status, StatusCode::OK, "{reply}");
    assert_eq!(reply["disposition"], "bound", "{reply}");
    assert_eq!(reply["repository_creation"]["created"], true);
    fs::remove_file(&path).unwrap();
    assert_eq!(create::create(&o, body).await.1, reply);
    assert_eq!(create::counts(&o), (0, 1));
}
