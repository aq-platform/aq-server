#![allow(dead_code)]

use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use jsonwebtoken::{Algorithm, EncodingKey, Header};
use rsa::RsaPrivateKey;
use rsa::pkcs1::EncodeRsaPrivateKey;
use rsa::traits::PublicKeyParts;
use serde_json::{Value, json};
use tokio::task::JoinHandle;

pub struct TestKeys {
    encoding: EncodingKey,
    n: String,
    e: String,
}

impl TestKeys {
    pub const KID: &'static str = "test-1";

    pub fn get() -> &'static TestKeys {
        static KEYS: OnceLock<TestKeys> = OnceLock::new();
        KEYS.get_or_init(|| {
            let key = RsaPrivateKey::new(&mut rand::thread_rng(), 2048).expect("rsa keygen");
            let pem = key.to_pkcs1_pem(rsa::pkcs8::LineEnding::LF).expect("pem");
            let public = key.to_public_key();
            TestKeys {
                encoding: EncodingKey::from_rsa_pem(pem.as_bytes()).expect("encoding key"),
                n: URL_SAFE_NO_PAD.encode(public.n().to_bytes_be()),
                e: URL_SAFE_NO_PAD.encode(public.e().to_bytes_be()),
            }
        })
    }

    /// JWKS containing the test public key under `kid = "test-1"`.
    pub fn jwk_set_json(&self) -> Value {
        self.jwk_set_json_with_kid(Self::KID)
    }

    pub fn jwk_set_json_with_kid(&self, kid: &str) -> Value {
        json!({"keys": [{
            "kty": "RSA", "alg": "RS256", "use": "sig",
            "kid": kid, "n": self.n, "e": self.e,
        }]})
    }

    pub fn mint(&self, claims: Value) -> String {
        self.mint_with_kid(Self::KID, claims)
    }

    pub fn mint_with_kid(&self, kid: &str, claims: Value) -> String {
        let mut header = Header::new(Algorithm::RS256);
        header.kid = Some(kid.to_string());
        jsonwebtoken::encode(&header, &claims, &self.encoding).expect("mint")
    }
}

pub struct JwksServer {
    pub base_url: String,
    pub handle: JoinHandle<()>,
    fetches: Arc<AtomicUsize>,
    body: Arc<Mutex<Value>>,
    delay_ms: Arc<AtomicU64>,
}

impl JwksServer {
    /// Makes every later response wait this long before answering.
    pub fn set_delay_ms(&self, ms: u64) {
        self.delay_ms.store(ms, Ordering::SeqCst);
    }

    pub fn fetch_count(&self) -> usize {
        self.fetches.load(Ordering::SeqCst)
    }

    pub fn set_body(&self, json: Value) {
        *self.body.lock().unwrap() = json;
    }
}

/// Serves `json` at `/jwks`, counting fetches. Returns the server handle.
pub async fn serve_jwks(json: Value) -> JwksServer {
    use axum::{Json, Router, extract::State, routing::get};

    #[derive(Clone)]
    struct S {
        fetches: Arc<AtomicUsize>,
        body: Arc<Mutex<Value>>,
        delay_ms: Arc<AtomicU64>,
    }
    let delay_ms = Arc::new(AtomicU64::new(0));
    let fetches = Arc::new(AtomicUsize::new(0));
    let body = Arc::new(Mutex::new(json));
    let state = S {
        fetches: fetches.clone(),
        body: body.clone(),
        delay_ms: delay_ms.clone(),
    };
    let app = Router::new()
        .route(
            "/jwks",
            get(|State(s): State<S>| async move {
                s.fetches.fetch_add(1, Ordering::SeqCst);
                let d = s.delay_ms.load(Ordering::SeqCst);
                if d > 0 {
                    tokio::time::sleep(std::time::Duration::from_millis(d)).await;
                }
                Json(s.body.lock().unwrap().clone())
            }),
        )
        .with_state(state);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let handle = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    JwksServer {
        base_url: format!("http://{addr}/jwks"),
        handle,
        fetches,
        body,
        delay_ms,
    }
}

/// Fixture-only actual profiled authority builder; never production seeding.
pub mod profiled;

pub mod supervisor;

/// A provider API stand-in for internal work tests.
pub mod fake_api;

pub mod native_started;

pub mod source_exports;

/// The role documents of the selection fixture and their one install helper.
pub mod roles;
pub mod selection;

pub mod native_preparation;

pub mod native_cancellation;
pub mod native_offer;

pub mod closure;
pub mod retry;

/// Shared source-only presence fixture; independent of phase protocol profile.
pub mod presence;
/// Spec 0008 relational-only seeding for sealed history counting tests.
pub mod sealed;
/// Runtimes with the production default worker stack size.
pub mod stack;

/// Runs a test body on its own thread with a large stack and a current-thread
/// runtime (as `#[tokio::test]` uses). For bodies whose debug-build async poll
/// frames, not production code, approach the default 2 MiB test-thread stack.
#[allow(dead_code)]
pub fn on_large_stack<F, Fut>(body: F)
where
    F: FnOnce() -> Fut + Send + 'static,
    Fut: std::future::Future<Output = ()>,
{
    let joined = std::thread::Builder::new()
        .name("large-stack-test".into())
        .stack_size(16 * 1024 * 1024)
        .spawn(move || {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("test runtime")
                .block_on(body())
        })
        .expect("spawn large-stack test thread")
        .join();
    if let Err(panic) = joined {
        std::panic::resume_unwind(panic);
    }
}

/// Save the shipped role `shipped` under the id `id`, enabled or not, as the
/// owner `actor` would in Settings (spec 0014).
pub async fn save_role(
    pool: &sqlx::PgPool,
    actor: uuid::Uuid,
    shipped: &str,
    id: &str,
    enabled: bool,
) {
    use aq_profiles::roles::Kind;
    let label = format!("roles/{shipped}.md");
    let document = aq_profiles::roles::default_documents()
        .into_iter()
        .find(|d| d.label == label)
        .expect("shipped role");
    let markdown = document
        .text
        .replace(&format!("id: {shipped}"), &format!("id: {id}"))
        .replace("enabled: true", &format!("enabled: {enabled}"));
    let revision = aq_role_settings::get(pool, Kind::Role, id)
        .await
        .unwrap()
        .map_or(0, |d| d.revision);
    let op = uuid::Uuid::new_v4();
    aq_role_settings::save(
        aq_role_settings::Writer::new(pool, actor, 1).edit(revision, op),
        Kind::Role,
        id,
        &markdown,
    )
    .await
    .unwrap();
}
/// Delete the role `id` as the owner `actor` would in Settings.
pub async fn delete_role(pool: &sqlx::PgPool, actor: uuid::Uuid, id: &str) {
    use aq_profiles::roles::Kind;
    let revision = aq_role_settings::get(pool, Kind::Role, id)
        .await
        .unwrap()
        .expect("stored role")
        .revision;
    let op = uuid::Uuid::new_v4();
    aq_role_settings::delete(
        aq_role_settings::Writer::new(pool, actor, 1).edit(revision, op),
        Kind::Role,
        id,
    )
    .await
    .unwrap();
}

/// Set the source-retention byte limits (the Settings value
/// `source-retention-limits`), as a fixture: the same row an owner's save
/// writes, with no revision bump.
pub async fn set_source_limits(pool: &sqlx::PgPool, staging: u64, bundle: u64) {
    let limits = json!({"max_staging_bytes": staging, "max_bundle_bytes": bundle});
    sqlx::query("UPDATE role_settings SET source_retention_limits=$1::jsonb WHERE singleton")
        .bind(limits.to_string())
        .execute(pool)
        .await
        .unwrap();
}

/// Wait until a session of this test's database waits on a lock: the
/// condition a test needs before it asserts that an operation is blocked.
/// It probes on its own connection, so a full pool does not stop it.
pub async fn until_lock_wait(pool: &sqlx::PgPool) {
    use sqlx::Connection;
    let mut probe = sqlx::PgConnection::connect_with(&pool.connect_options())
        .await
        .unwrap();
    let waiting = "SELECT EXISTS(SELECT 1 FROM pg_stat_activity \
                   WHERE datname=current_database() AND wait_event_type='Lock')";
    while !sqlx::query_scalar::<_, bool>(waiting)
        .fetch_one(&mut probe)
        .await
        .unwrap()
    {
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
}

/// Spec 0017 §6.4: the deploy example `[environment_base]` block, the shape
/// server-image.yml emits for the host's vault config.
#[cfg(feature = "project_environments")]
pub const ENVIRONMENT_BASE_EXAMPLE: &str =
    include_str!("../../../../deploy/environment-base.example.toml");

/// Starts `state` as the server starts (`role_settings::install`) with the
/// vault config `config.toml` holding `block` (`None`: no `[environment_base]`).
/// The config goes through the server's own loader. Returns the loaded base.
#[cfg(feature = "project_environments")]
pub async fn start_with_environment_base(
    state: &mut aq_server::AppState,
    block: Option<&str>,
) -> Option<aq_environments::commands::Base> {
    const MINIMAL: &str = "format_version = 1\nenvironment = \"development\"\n\n\
        [server]\nadmin_bind = \"127.0.0.1:0\"\nworker_bind = \"127.0.0.1:0\"\n\
        public_origin = \"http://127.0.0.1:8080\"\n\n\
        [auth]\nmode = \"dev\"\ndev_email = \"owner@localhost\"\n\n\
        [bootstrap]\nenabled = false\n";
    let vault = tempfile::tempdir().unwrap();
    let text = format!("{MINIMAL}\n{}", block.unwrap_or_default());
    std::fs::write(vault.path().join("config.toml"), text).unwrap();
    let loaded = aq_server::config::load(vault.path()).expect("the vault config loads");
    let mut config = (*state.config).clone();
    config.environment_base = loaded.environment_base.clone();
    state.config = Arc::new(config);
    aq_server::test_support::start_role_settings(state).await;
    loaded.environment_base
}
