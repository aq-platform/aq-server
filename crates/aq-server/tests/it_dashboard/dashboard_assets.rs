//! Real human/machine routers and PostgreSQL authorization; identity verification
//! is injected deterministically here, not a substitute for existing JWT tests.
use aq_server::{
    AppState, build_admin_router, build_admin_router_with_dashboard, build_worker_router,
    dashboard_assets::DashboardAssets,
    identity::{IdentityError, IdentityVerifier, VerifiedIdentity},
    store::Role,
    test_support::TestDb,
};
use async_trait::async_trait;
use axum::{
    Router,
    body::Body,
    http::{HeaderMap, Request, StatusCode},
};
use http_body_util::BodyExt;
use sha2::{Digest, Sha256};
use std::sync::Arc;
use tower::ServiceExt;

#[path = "../support/dashboard_bundle.rs"]
mod test_bundle;

const INDEX: &[u8] = b"<!doctype html><title>dashboard fixture</title>";
const JS: &[u8] = b"console.log('dashboard fixture')";
struct VerifiedFixture;
#[async_trait]
impl IdentityVerifier for VerifiedFixture {
    async fn verify(&self, headers: &HeaderMap) -> Result<VerifiedIdentity, IdentityError> {
        let email = headers
            .get("x-test-verified-email")
            .ok_or(IdentityError::Missing)?
            .to_str()
            .map_err(|_| IdentityError::Invalid("fixture header".into()))?;
        Ok(VerifiedIdentity {
            issuer: "fixture".into(),
            subject: email.into(),
            email: email.into(),
        })
    }
}
pub(super) fn bundle() -> tempfile::TempDir {
    let root = tempfile::tempdir().unwrap();
    test_bundle::write_bundle(root.path(), INDEX, JS);
    std::fs::write(
        root.path().join("assets/not-listed.js"),
        b"must never serve",
    )
    .unwrap();
    root
}
pub(super) async fn state() -> (TestDb, AppState) {
    let db = TestDb::create().await;
    let store = db.store().await;
    let config = toml::from_str(
        r#"
format_version=1
environment="production"
[server]
admin_bind="127.0.0.1:0"
worker_bind="127.0.0.1:0"
public_origin="https://aq.example.test"
[auth]
mode="cloudflare_access"
team_domain="fixture.cloudflareaccess.com"
audience="fixture"
[bootstrap]
enabled=false
"#,
    )
    .unwrap();
    let now = chrono::Utc::now();
    store
        .bootstrap_owner("owner@example.test", "fixture", "owner@example.test", now)
        .await
        .unwrap();
    store
        .invite_user("viewer@example.test", Role::Viewer, now)
        .await
        .unwrap();
    let state = AppState {
        internal_work: Default::default(),
        agent_access: None,
        source_retention: None,
        config: Arc::new(config),
        store,
        identity: Arc::new(VerifiedFixture),
        clock: Arc::new(chrono::Utc::now),
    };
    (db, state)
}
pub(super) async fn request(
    app: &Router,
    mut builder: axum::http::request::Builder,
    email: Option<&str>,
) -> (StatusCode, HeaderMap, Vec<u8>) {
    if let Some(email) = email {
        builder = builder.header("x-test-verified-email", email);
    }
    let response = app
        .clone()
        .oneshot(builder.body(Body::empty()).unwrap())
        .await
        .unwrap();
    let status = response.status();
    let headers = response.headers().clone();
    let bytes = response
        .into_body()
        .collect()
        .await
        .unwrap()
        .to_bytes()
        .to_vec();
    (status, headers, bytes)
}
#[tokio::test]
async fn current_owner_viewer_and_removed_user_authenticate_each_get_and_head() {
    let (db, state) = state().await;
    let root = bundle();
    let assets = Arc::new(DashboardAssets::load(root.path()).unwrap());
    let app = build_admin_router_with_dashboard(state, assets);
    for path in [
        "/",
        "/assets/app.js",
        "/work/task_1",
        "/results/result-1/revisions/2",
        "/playbooks/runs/run-1",
    ] {
        assert_authenticated_gets(&app, path).await;
    }
    for path in ["/", "/assets/app.js"] {
        let (status, headers, body) =
            request(&app, Request::head(path), Some("viewer@example.test")).await;
        assert_eq!(status, StatusCode::OK);
        assert!(body.is_empty());
        let length: usize = headers["content-length"].to_str().unwrap().parse().unwrap();
        let expected = if path == "/" { INDEX } else { JS };
        assert_eq!(length, expected.len());
        assert_eq!(
            request(&app, Request::head(path), None).await.0,
            StatusCode::UNAUTHORIZED
        );
    }
    let pool = db.pool().await;
    sqlx::query("DELETE FROM users WHERE email='viewer@example.test'")
        .execute(&pool)
        .await
        .unwrap();
    for path in ["/", "/assets/app.js"] {
        assert_eq!(
            request(&app, Request::get(path), Some("viewer@example.test"))
                .await
                .0,
            StatusCode::FORBIDDEN
        );
    }
}
#[tokio::test]
async fn exact_spa_paths_do_not_capture_api_machine_unknown_assets_or_traversal() {
    let (_db, state) = state().await;
    let root = bundle();
    let assets = Arc::new(DashboardAssets::load(root.path()).unwrap());
    let app = build_admin_router_with_dashboard(state.clone(), assets);
    let worker = build_worker_router(state.clone());
    let api_only = build_admin_router(state);
    assert_only_spa_paths(&app).await;
    let me = request(&app, Request::get("/api/me"), Some("owner@example.test")).await;
    assert_json_response(me, StatusCode::OK, "/api/me");
    assert_eq!(
        request(&app, Request::post("/settings"), Some("owner@example.test"))
            .await
            .0,
        StatusCode::FORBIDDEN
    );
    let (status, headers, _) = request(
        &app,
        Request::post("/settings")
            .header("x-aq-request", "1")
            .header("origin", "https://aq.example.test"),
        Some("owner@example.test"),
    )
    .await;
    assert_eq!(status, StatusCode::METHOD_NOT_ALLOWED);
    assert_eq!(headers["content-type"], "application/json");
    for router in [&worker, &api_only] {
        for path in ["/", "/work/a", "/assets/app.js"] {
            let (status, headers, _) =
                request(router, Request::get(path), Some("owner@example.test")).await;
            assert_eq!(status, StatusCode::NOT_FOUND, "{path}");
            assert_eq!(headers["content-type"], "application/json");
        }
    }
}
#[tokio::test]
async fn actual_local_human_http_serves_loaded_bytes_after_source_removal() {
    let (_db, state) = state().await;
    let root = bundle();
    let assets = Arc::new(DashboardAssets::load(root.path()).unwrap());
    let app = build_admin_router_with_dashboard(state, assets);
    root.close().unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let task = tokio::spawn(async move {
        axum::serve(
            listener,
            app.into_make_service_with_connect_info::<std::net::SocketAddr>(),
        )
        .await
        .unwrap()
    });
    let client = reqwest::Client::builder()
        .no_proxy()
        .timeout(std::time::Duration::from_secs(2))
        .build()
        .unwrap();
    for (path, expected) in [("/agents/physical-session", INDEX), ("/assets/app.js", JS)] {
        let response = client
            .get(format!("http://{address}{path}"))
            .header("x-test-verified-email", "viewer@example.test")
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.bytes().await.unwrap().as_ref(), expected);
    }
    assert_eq!(
        client
            .get(format!("http://{address}/"))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::UNAUTHORIZED
    );
    task.abort();
    let _ = task.await;
}

#[tokio::test]
async fn server_image_serves_pinned_dashboard_digest() {
    let repo = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let root = tempfile::tempdir().unwrap();
    let checked = std::process::Command::new("python3")
        .arg(repo.join("scripts/check-dashboard-candidate.py"))
        .arg("--extract")
        .arg(root.path())
        .output()
        .unwrap();
    assert!(
        checked.status.success(),
        "{}",
        String::from_utf8_lossy(&checked.stderr)
    );
    let pin: serde_json::Value = serde_json::from_slice(
        &std::fs::read(repo.join("vendor/dashboard-candidate.json")).unwrap(),
    )
    .unwrap();
    let assets = Arc::new(DashboardAssets::load(root.path()).unwrap());
    assert_eq!(
        format!("sha256:{}", assets.digest()),
        pin["dashboard_digest"]
    );
    let manifest: serde_json::Value = serde_json::from_slice(
        &std::fs::read(root.path().join("dashboard-manifest.json")).unwrap(),
    )
    .unwrap();
    let (_db, state) = state().await;
    let app = build_admin_router_with_dashboard(state, assets);
    assert_release_bootstrap(&app, &manifest, &pin).await;
    assert_release_routes(&app, root.path()).await;
    let asset = manifest["files"]
        .as_object()
        .unwrap()
        .keys()
        .find(|p| p.ends_with(".js"))
        .unwrap();
    assert_script(&app, asset, &manifest["files"][asset]).await;
    for path in [
        format!("/{asset}"),
        "/dashboard-manifest.json".into(),
        "/api/v1/bootstrap".into(),
        "/api/missing".into(),
    ] {
        let (status, headers, _) = request(&app, Request::get(path.as_str()), None).await;
        assert!(status.is_client_error());
        assert_eq!(headers["cache-control"], "no-store");
    }
}
#[tokio::test]
async fn browser_navigation_to_an_unknown_page_loads_the_app_with_404() {
    // QA SO-02: a hard-loaded unknown route showed the raw JSON 404.
    let (_db, state) = state().await;
    let root = bundle();
    let assets = Arc::new(DashboardAssets::load(root.path()).unwrap());
    let app = build_admin_router_with_dashboard(state.clone(), assets);
    let api_only = build_admin_router(state);
    for path in [
        "/nonexistent",
        "/overview/extra",
        "/knowledge/a/b",
        "/work/a%2fb",
        "/settings/",
    ] {
        let (status, headers, body) = browse(&app, path, Some("owner@example.test")).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{path}");
        assert_html(&headers, &body, path);
    }
    // API, machine and asset paths, non-browser clients, unauthenticated
    // visitors and a router without a bundle keep the JSON answers.
    for (router, path, email) in [
        (&app, "/api/missing", Some("owner@example.test")),
        (&app, "/api", Some("owner@example.test")),
        (&app, "/v1/worker/missing", Some("owner@example.test")),
        (&app, "/assets/missing.js", Some("owner@example.test")),
        (&app, "/nonexistent", None),
        (&api_only, "/nonexistent", Some("owner@example.test")),
    ] {
        let (status, headers, _) = browse(router, path, email).await;
        assert_ne!(status, StatusCode::OK, "{path}");
        assert_eq!(headers["content-type"], "application/json", "{path}");
    }
    let (status, headers, _) = request(
        &app,
        Request::get("/nonexistent"),
        Some("owner@example.test"),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(headers["content-type"], "application/json");
}
async fn browse(app: &Router, path: &str, email: Option<&str>) -> (StatusCode, HeaderMap, Vec<u8>) {
    request(
        app,
        Request::get(path).header("accept", "text/html,application/xhtml+xml,*/*;q=0.8"),
        email,
    )
    .await
}

async fn assert_authenticated_gets(app: &Router, path: &str) {
    let anonymous = request(app, Request::get(path), None).await;
    assert_json_response(anonymous, StatusCode::UNAUTHORIZED, path);
    for email in ["owner@example.test", "viewer@example.test"] {
        let (status, headers, body) = request(app, Request::get(path), Some(email)).await;
        assert_eq!(status, StatusCode::OK, "{path} {email}");
        assert_eq!(headers["cache-control"], "no-cache");
        assert_eq!(headers["x-content-type-options"], "nosniff");
        let expected = if path.starts_with("/assets/") {
            JS
        } else {
            INDEX
        };
        assert_eq!(body, expected, "{path}");
    }
}

async fn assert_only_spa_paths(app: &Router) {
    for path in [
        "/overview",
        "/supervisor",
        "/supervisors",
        "/performance",
        "/performance/tasks/a",
        "/work",
        "/work/a.b_-9",
        "/results",
        "/results/a/revisions/v1",
        "/decisions",
        "/decisions/a",
        "/agents",
        "/agents/a",
        "/agents/worker/a",
        "/playbooks",
        "/playbooks/runs/a",
        "/playbooks/runs/event-sha256:0af",
        "/playbooks/runs/event-sha256%3A0af",
        "/playbooks/runs/sha256:0af",
        "/playbooks/runs/sha256%3A0af",
        "/knowledge",
        "/knowledge/a",
        "/settings",
    ] {
        assert_eq!(
            request(app, Request::get(path), Some("owner@example.test"))
                .await
                .0,
            StatusCode::OK,
            "{path}"
        );
    }
    for path in [
        "/projects",
        "/unknown",
        "/api/missing",
        "/v1/worker/missing",
        "/assets/missing.js",
        "/assets/not-listed.js",
        "/assets/app.js.map",
        "/work/..",
        "/work/%2e%2e",
        "/work/a%2fb",
        "/work/event-sha256:0af",
        "/performance/tasks/a%2fb",
        "/agents/worker/..",
        "/playbooks/runs/event-sha256%3A..",
        "/playbooks/runs/sha256:..",
        "/assets/../index.html",
        "/settings/",
        "/knowledge/a/b",
    ] {
        let response = request(app, Request::get(path), Some("owner@example.test")).await;
        assert_json_response(response, StatusCode::NOT_FOUND, path);
    }
}

async fn assert_release_bootstrap(
    app: &Router,
    manifest: &serde_json::Value,
    pin: &serde_json::Value,
) {
    let (status, headers, body) = request(
        app,
        Request::get("/api/v1/bootstrap"),
        Some("owner@example.test"),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(headers["cache-control"], "no-store");
    let bootstrap: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(
        bootstrap["data"]["product"]["dashboard_digest"],
        pin["dashboard_digest"]
    );
    let capabilities = bootstrap["data"]["capabilities"].as_array().unwrap();
    for required in manifest["required_capabilities"].as_array().unwrap() {
        assert!(
            capabilities.iter().any(|cap| cap["name"] == *required),
            "missing capability {required}"
        );
    }
    for required in manifest["required_api_versions"].as_array().unwrap() {
        assert!(
            bootstrap["data"]["contracts"]
                .as_array()
                .unwrap()
                .iter()
                .any(|contract| contract["version"] == *required),
            "missing API {required}"
        );
    }
}

async fn assert_release_routes(app: &Router, root: &std::path::Path) {
    for path in [
        "/",
        "/index.html",
        "/dashboard-manifest.json",
        "/work/task_1",
    ] {
        for method in ["GET", "HEAD"] {
            let (status, headers, body) = request(
                app,
                Request::builder().method(method).uri(path),
                Some("owner@example.test"),
            )
            .await;
            assert_eq!(status, StatusCode::OK, "{path}");
            assert_eq!(headers["cache-control"], "no-cache", "{path}");
            if method == "HEAD" {
                assert!(body.is_empty());
            } else {
                let file = if path == "/dashboard-manifest.json" {
                    "dashboard-manifest.json"
                } else {
                    "index.html"
                };
                assert_eq!(body, std::fs::read(root.join(file)).unwrap());
            }
        }
    }
}

async fn assert_script(app: &Router, asset: &str, entry: &serde_json::Value) {
    for method in ["GET", "HEAD"] {
        let (status, headers, body) = request(
            app,
            Request::builder().method(method).uri(format!("/{asset}")),
            Some("owner@example.test"),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            headers["cache-control"],
            "private, max-age=31536000, immutable"
        );
        if method == "HEAD" {
            assert!(body.is_empty());
        } else {
            assert_eq!(hex::encode(Sha256::digest(&body)), entry["sha256"]);
            assert_eq!(body.len() as u64, entry["bytes"]);
        }
    }
}

fn assert_json_response(
    response: (StatusCode, HeaderMap, Vec<u8>),
    expected: StatusCode,
    path: &str,
) {
    let (status, headers, body) = response;
    assert_eq!(status, expected, "{path}");
    assert_eq!(headers["content-type"], "application/json", "{path}");
    serde_json::from_slice::<serde_json::Value>(&body).unwrap_or_else(|e| panic!("{path}: {e}"));
}
fn assert_html(headers: &HeaderMap, body: &[u8], path: &str) {
    assert_eq!(
        headers["content-type"], "text/html; charset=utf-8",
        "{path}"
    );
    assert_eq!(body, INDEX, "{path}");
}
