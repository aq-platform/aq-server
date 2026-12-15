//! Persistent supervisor sessions and scoped conversation routes.
use aq_server::{
    AppState,
    agent_access::supervisor_conversation::{self as conversation},
    config::Config,
    identity::verifier_from_config,
    store::User,
    test_support::{TestDb, with_store_profile},
};
use axum::{
    Router,
    body::Body,
    http::{Request, StatusCode},
};
use chrono::{TimeZone, Utc};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use sqlx::PgPool;
use std::sync::Arc;
use tower::ServiceExt;
use uuid::Uuid;
mod activity;
mod global_tools;
mod inbox;
mod login;
mod owner;
mod owner_gates;
mod panes;
mod stream;
struct Fixture {
    db: Arc<TestDb>,
    state: AppState,
    user: User,
    pool: PgPool,
    app: Router,
    actor: Uuid,
    conversation: Uuid,
    /// Milliseconds added to the fixed request clock (agile-vault-27 expiry).
    skew: Arc<std::sync::atomic::AtomicI64>,
}
impl Fixture {
    async fn new(version: u32) -> Self {
        Self::configured(version, "").await
    }
    /// `extra` is appended to the vault `config.toml` (a trailing table).
    async fn configured(version: u32, extra: &str) -> Self {
        let db = Arc::new(TestDb::create().await);
        let store = with_store_profile(version, db.store()).await;
        let now = Utc.timestamp_millis_opt(1_000_000).unwrap();
        let skew = Arc::new(std::sync::atomic::AtomicI64::new(0));
        let clock_skew = skew.clone();
        let user = store
            .bootstrap_owner("owner@localhost", "dev", "owner@localhost", now)
            .await
            .unwrap()
            .unwrap();
        let config: Config = toml::from_str(&("format_version=1\nenvironment='development'\n[server]\nadmin_bind='127.0.0.1:0'\nworker_bind='127.0.0.1:0'\npublic_origin='http://127.0.0.1:8080'\n[auth]\nmode='dev'\ndev_email='owner@localhost'\n[bootstrap]\nowner_email='owner@localhost'\nenabled=true\n".to_owned() + extra)).unwrap();
        let state = AppState {
            internal_work: Default::default(),
            store,
            identity: verifier_from_config(&config.auth, reqwest::Client::new()),
            config: Arc::new(config),
            clock: Arc::new(move || {
                now + chrono::Duration::milliseconds(
                    clock_skew.load(std::sync::atomic::Ordering::SeqCst),
                )
            }),
            agent_access: None,
            source_retention: None,
        };
        let app = conversation::routes(&state)
            .merge(conversation::supervisor_routes(&state))
            .with_state(state.clone());
        let pool = db.pool().await;
        let conversation =
            sqlx::query_scalar("SELECT conversation_id FROM global_supervisor_conversation")
                .fetch_one(&pool)
                .await
                .unwrap();
        let f = Self {
            db,
            state,
            user,
            pool,
            app,
            actor: Uuid::new_v4(),
            conversation,
            skew,
        };
        sqlx::query("UPDATE supervisor_controls SET enabled=true,profile='{}',approved_by=$2 WHERE conversation_id=$1")
            .bind(f.conversation).bind(f.user.id).execute(&f.pool).await.unwrap();
        let actor =
            sqlx::query_scalar("SELECT actor_id FROM supervisor_controls WHERE conversation_id=$1")
                .bind(f.conversation)
                .fetch_one(&f.pool)
                .await
                .unwrap();
        Self { actor, ..f }
    }
    /// Makes the supervisor the one the binding trigger created for `project`.
    async fn scope_to(&mut self, project: Uuid) {
        self.conversation = sqlx::query_scalar(
            "SELECT conversation_id FROM supervisor_conversation_ids WHERE project_id=$1",
        )
        .bind(project)
        .fetch_one(&self.pool)
        .await
        .unwrap();
        self.actor =
            sqlx::query_scalar("SELECT actor_id FROM supervisor_controls WHERE conversation_id=$1")
                .bind(self.conversation)
                .fetch_one(&self.pool)
                .await
                .unwrap();
        sqlx::query(
        "UPDATE supervisor_controls SET enabled=true,profile='{}',approved_by=$2 WHERE actor_id=$1",
    )
    .bind(self.actor)
    .bind(self.user.id)
    .execute(&self.pool)
    .await
    .unwrap();
    }
    async fn token(&self) -> String {
        let project = sqlx::query_scalar(
            "SELECT project_id FROM supervisor_conversation_ids WHERE conversation_id=$1",
        )
        .bind(self.conversation)
        .fetch_one(&self.pool)
        .await
        .unwrap();
        crate::common::supervisor::session_token(&self.pool, project, 999_000).await
    }
    async fn post(&self, path: &str, token: Option<&str>, value: Value) -> (StatusCode, Value) {
        let mut request = Request::builder()
            .method("POST")
            .uri(path)
            .header("content-type", "application/json");
        request = if let Some(token) = token {
            request.header("authorization", format!("Bearer {token}"))
        } else {
            request
                .header("x-aq-dev-email", "owner@localhost")
                .header("x-aq-request", "1")
        };
        let response = self
            .app
            .clone()
            .oneshot(request.body(Body::from(value.to_string())).unwrap())
            .await
            .unwrap();
        let status = response.status();
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        (status, serde_json::from_slice(&bytes).unwrap())
    }
    async fn human(&self, method: &str, path: &str, body: Option<Value>) -> (StatusCode, Value) {
        let request = Request::builder()
            .method(method)
            .uri(path)
            .header("content-type", "application/json")
            .header("x-aq-dev-email", "owner@localhost")
            .header("x-aq-request", "1");
        let body = body.map_or_else(Body::empty, |v| Body::from(v.to_string()));
        let response = self
            .app
            .clone()
            .oneshot(request.body(body).unwrap())
            .await
            .unwrap();
        let status = response.status();
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        )
    }
    fn marker_path(&self) -> String {
        format!("/api/human/conversations/{}/read-marker", self.conversation)
    }
    fn history_path(&self) -> String {
        format!("/api/human/conversations/{}/messages", self.conversation)
    }
    async fn send(&self) -> Uuid {
        let id = Uuid::new_v4();
        let (status, result) = self.post(&format!("/api/human/conversations/{}/messages", self.conversation), None, json!({"operation_id":Uuid::new_v4(),"message_id":id,"expected_conversation_revision":"1","body":"next owner message","context":[],"attachments":[]})).await;
        assert_eq!(status, StatusCode::OK, "{result}");
        id
    }
}

fn conversation_schema(v: &Value) {
    let s: Value = serde_json::from_str(include_str!(
        "../../../../protocol/human-supervisor-conversation/v1/schema.json"
    ))
    .unwrap();
    assert!(aq_agent_api::check(&s, &s, v), "public schema {v}");
}

#[test]
fn attachment_fixtures_match_schema_and_published_digest() {
    use sha2::Digest as _;
    let schema =
        include_bytes!("../../../../protocol/human-supervisor-conversation/v1/schema.json");
    let pinned =
        include_str!("../../../../protocol/human-supervisor-conversation/v1/schema.sha256");
    assert_eq!(
        format!("sha256:{}", hex::encode(sha2::Sha256::digest(schema))),
        pinned.trim(),
        "update schema.sha256 and README when the schema changes"
    );
    let history: Value = serde_json::from_str(include_str!(
        "../../../../protocol/human-supervisor-conversation/v1/history-attachments.example.json"
    ))
    .unwrap();
    conversation_schema(&history);
    let draft = &history["items"][1]["attachments"][0];
    assert_eq!(
        draft["payload_digest"],
        format!(
            "sha256:{}",
            aq_agent_api::digest(&draft["payload"]).unwrap()
        )
    );
    let s: Value = serde_json::from_slice(schema).unwrap();
    let request: Value = serde_json::from_str(include_str!(
        "../../../../protocol/human-supervisor-conversation/v1/reply-attachments.example.json"
    ))
    .unwrap();
    for a in request["attachments"].as_array().unwrap() {
        assert!(aq_agent_api::check(
            &s,
            &s["$defs"]["ReplyAttachmentRequest"],
            a
        ));
    }
    // Additive: a pre-attachment supervisor item remains valid.
    let mut old = history.clone();
    old["items"][1]
        .as_object_mut()
        .unwrap()
        .remove("attachments");
    conversation_schema(&old);
    old["items"][1]["attachments"] = json!([{"type": "unknown"}]);
    assert!(!aq_agent_api::check(&s, &s, &old));
    // Owner upload contract: discovery, upload state and structured refusals.
    let example = |raw: &str| -> Value { serde_json::from_str(raw).unwrap() };
    let discovery = example(include_str!(
        "../../../../protocol/human-supervisor-conversation/v1/discovery.example.json"
    ));
    conversation_schema(&discovery);
    assert_eq!(
        discovery["attachments"],
        serde_json::to_value(aq_supervisor_control::attachments::capability(
            &Default::default()
        ))
        .unwrap(),
        "the published example advertises the enforced limits"
    );
    let mut legacy = discovery.clone();
    legacy.as_object_mut().unwrap().remove("attachments");
    conversation_schema(&legacy);
    for raw in [
        include_str!(
            "../../../../protocol/human-supervisor-conversation/v1/attachment-upload.example.json"
        ),
        include_str!(
            "../../../../protocol/human-supervisor-conversation/v1/attachment-error.example.json"
        ),
    ] {
        conversation_schema(&example(raw));
    }
    let types = &s["$defs"]["AttachmentMediaType"]["enum"];
    assert_eq!(
        types,
        &json!(aq_supervisor_control::attachments::MEDIA_TYPES),
        "schema media types match the server"
    );
}

/// agile-vault-27: one raw request (owner dev headers unless a bearer is given).
async fn raw(
    f: &Fixture,
    method: &str,
    path: &str,
    content_type: Option<&str>,
    token: Option<&str>,
    body: Vec<u8>,
) -> (StatusCode, axum::http::HeaderMap, Vec<u8>) {
    let mut request = Request::builder().method(method).uri(path);
    if let Some(t) = content_type {
        request = request.header("content-type", t);
    }
    request = match token {
        Some(token) => request.header("authorization", format!("Bearer {token}")),
        None => request
            .header("x-aq-dev-email", "owner@localhost")
            .header("x-aq-request", "1"),
    };
    let response = f
        .app
        .clone()
        .oneshot(request.body(Body::from(body)).unwrap())
        .await
        .unwrap();
    let (status, headers) = (response.status(), response.headers().clone());
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    (status, headers, bytes.to_vec())
}
fn attachment_path(f: &Fixture, id: Uuid) -> String {
    format!(
        "/api/human/conversations/{}/attachments/{id}",
        f.conversation
    )
}
async fn upload(
    f: &Fixture,
    id: Uuid,
    name: &str,
    media: &str,
    bytes: &[u8],
) -> (StatusCode, Value) {
    let name: String = name.bytes().map(|b| format!("%{b:02X}")).collect();
    let (status, _, body) = raw(
        f,
        "PUT",
        &format!("{}?name={name}", attachment_path(f, id)),
        Some(media),
        None,
        bytes.to_vec(),
    )
    .await;
    (status, serde_json::from_slice(&body).unwrap_or(Value::Null))
}
fn sha(bytes: &[u8]) -> String {
    use sha2::Digest as _;
    format!("sha256:{}", hex::encode(sha2::Sha256::digest(bytes)))
}

#[tokio::test]
async fn staged_attachments_expire_and_are_bounded_per_conversation() {
    let f = Fixture::new(aq_server::STATE_FORMAT_VERSION).await;
    let old = Uuid::new_v4();
    let (status, _) = upload(&f, old, "old.txt", "text/plain", b"old").await;
    assert_eq!(status, StatusCode::CREATED);
    f.skew
        .store(86_400_000, std::sync::atomic::Ordering::SeqCst);
    let request = json!({"operation_id":Uuid::new_v4(),"message_id":Uuid::new_v4(),"expected_conversation_revision":"1","body":"late","context":[],"attachments":[{"id":old,"digest":sha(b"old")}]});
    let (status, receipt) = f.post(&f.history_path(), None, request).await;
    assert_eq!(status, StatusCode::CONFLICT, "{receipt}");
    assert_eq!(receipt["reason"], "attachment_unavailable");
    let (status, _, _) = raw(&f, "GET", &attachment_path(&f, old), None, None, vec![]).await;
    assert_eq!(
        status,
        StatusCode::NOT_FOUND,
        "expired staged files are gone"
    );
    for i in 0..16 {
        let (status, body) =
            upload(&f, Uuid::new_v4(), &format!("{i}.txt"), "text/plain", b"x").await;
        assert_eq!(status, StatusCode::CREATED, "{i}: {body}");
    }
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM global_supervisor_attachments")
        .fetch_one(&f.pool)
        .await
        .unwrap();
    assert_eq!(count, 16, "the expired row was purged on upload");
    let (status, body) = upload(&f, Uuid::new_v4(), "17.txt", "text/plain", b"x").await;
    assert_eq!(
        status,
        StatusCode::SERVICE_UNAVAILABLE,
        "staged quota: {body}"
    );
    assert_eq!(body["error"], "attachment_capacity_exhausted");
}

/// A minimal stored ZIP with the named empty entries (built at runtime).
fn zip(names: &[&str]) -> Vec<u8> {
    let (mut out, mut directory) = (Vec::new(), Vec::new());
    for name in names {
        let offset = out.len() as u32;
        out.extend(b"PK\x03\x04\x14\0");
        out.extend([0; 20]);
        out.extend((name.len() as u16).to_le_bytes());
        out.extend([0, 0]);
        out.extend(name.as_bytes());
        directory.extend(b"PK\x01\x02\x14\0\x14\0");
        directory.extend([0; 20]);
        directory.extend((name.len() as u16).to_le_bytes());
        directory.extend([0; 12]);
        directory.extend(offset.to_le_bytes());
        directory.extend(name.as_bytes());
    }
    let start = out.len() as u32;
    out.extend(&directory);
    out.extend(b"PK\x05\x06\0\0\0\0");
    out.extend((names.len() as u16).to_le_bytes());
    out.extend((names.len() as u16).to_le_bytes());
    out.extend((directory.len() as u32).to_le_bytes());
    out.extend(start.to_le_bytes());
    out.extend([0, 0]);
    out
}
const DOCX: &str = "application/vnd.openxmlformats-officedocument.wordprocessingml.document";
/// One request as another current owner (`second@localhost`).
async fn as_second(f: &Fixture, method: &str, path: &str) -> (StatusCode, Value) {
    let request = Request::builder()
        .method(method)
        .uri(path)
        .header("x-aq-dev-email", "second@localhost")
        .header("x-aq-request", "1")
        .body(Body::empty())
        .unwrap();
    let response = f.app.clone().oneshot(request).await.unwrap();
    let status = response.status();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}
fn refusal(status: StatusCode, body: &Value) -> (StatusCode, &str) {
    conversation_schema(body);
    (status, body["error"].as_str().unwrap_or(""))
}

#[tokio::test]
async fn owner_attachment_contract_supports_documents_metadata_unstage_and_denial() {
    let mut f = Fixture::new(aq_server::STATE_FORMAT_VERSION).await;
    sqlx::query("INSERT INTO users(id,email,role,issuer,subject,created_at) VALUES($1,'second@localhost','owner','dev','second@localhost',now())")
        .bind(Uuid::new_v4())
        .execute(&f.pool)
        .await
        .unwrap();
    let docx = zip(&["[Content_Types].xml", "_rels/.rels", "word/document.xml"]);
    let pdf = b"%PDF-1.7\n1 0 obj << >> endobj\ntrailer << >>\n%%EOF\n".to_vec();
    let markdown = "# Plan\n\n- r\u{e9}sum\u{e9}\n".as_bytes().to_vec();
    let files = [
        (Uuid::new_v4(), "design notes.docx", DOCX, docx.clone()),
        (Uuid::new_v4(), "spec.pdf", "application/pdf", pdf),
        (Uuid::new_v4(), "plan.md", "text/markdown", markdown),
        (
            Uuid::new_v4(),
            "notes.txt",
            "text/plain",
            b"plain notes\n".to_vec(),
        ),
    ];
    let meta = |f: &Fixture, id: Uuid| format!("{}/metadata", attachment_path(f, id));
    for (id, name, media, bytes) in &files {
        let (status, staged) = upload(&f, *id, name, media, bytes).await;
        assert_eq!(status, StatusCode::CREATED, "{name}: {staged}");
        conversation_schema(&staged);
        assert_eq!(
            (&staged["media_type"], &staged["digest"]),
            (&json!(media), &json!(sha(bytes)))
        );
        let (status, read) = f.human("GET", &meta(&f, *id), None).await;
        assert_eq!((status, &read), (StatusCode::OK, &staged), "metadata");
        let (status, headers, served) =
            raw(&f, "GET", &attachment_path(&f, *id), None, None, vec![]).await;
        assert_eq!((status, &served), (StatusCode::OK, bytes));
        assert_eq!(headers["content-type"], *media);
    }
    // Unsupported, unreadable and oversized inputs carry structured codes.
    let id = Uuid::new_v4();
    let put = format!("{}?name=a.txt", attachment_path(&f, id));
    let (status, _, body) = raw(&f, "PUT", &put, None, None, b"x".to_vec()).await;
    let body: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(
        refusal(status, &body),
        (
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            "attachment_media_type_unsupported"
        )
    );
    let (unsupported, unreadable, large) = (
        (
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            "attachment_media_type_unsupported",
        ),
        (StatusCode::BAD_REQUEST, "attachment_unreadable"),
        (StatusCode::PAYLOAD_TOO_LARGE, "attachment_too_large"),
    );
    for (media, bytes, want) in [
        (
            "application/msword",
            b"\xd0\xcf\x11\xe0".to_vec(),
            unsupported,
        ),
        (
            DOCX,
            zip(&["[Content_Types].xml", "xl/workbook.xml"]),
            unreadable,
        ),
        (DOCX, docx[..docx.len() - 1].to_vec(), unreadable),
        ("application/pdf", b"%PDF-1.7\n1 0 obj".to_vec(), unreadable),
        ("text/markdown", b"\xc3\x28".to_vec(), unreadable),
        ("text/plain", vec![b'x'; (1 << 20) + 1], large),
    ] {
        let (status, body) = upload(&f, id, "file", media, &bytes).await;
        assert_eq!(refusal(status, &body), want, "{media}: {body}");
    }
    let (status, body) = upload(&f, id, "", "text/plain", b"x").await;
    assert_eq!(
        refusal(status, &body),
        (StatusCode::BAD_REQUEST, "attachment_name_invalid")
    );
    let (status, body) = upload(&f, files[3].0, "notes.txt", "text/plain", b"changed").await;
    assert_eq!(
        refusal(status, &body),
        (StatusCode::CONFLICT, "attachment_id_conflict")
    );
    let not_found = (StatusCode::NOT_FOUND, "attachment_not_found");
    // Another owner sees none of these staged files and cannot unstage them.
    for (id, ..) in &files {
        for (method, path) in [
            ("GET", meta(&f, *id)),
            ("GET", attachment_path(&f, *id)),
            ("DELETE", attachment_path(&f, *id)),
        ] {
            let (status, body) = as_second(&f, method, &path).await;
            assert_eq!(refusal(status, &body), not_found, "{method} {path}");
        }
    }
    // Unstage: 204, then gone everywhere; a stale ref is refused; the id is reusable.
    let gone = files[3].0;
    let (status, _, body) = raw(&f, "DELETE", &attachment_path(&f, gone), None, None, vec![]).await;
    assert_eq!((status, body.len()), (StatusCode::NO_CONTENT, 0));
    let (status, body) = f.human("DELETE", &attachment_path(&f, gone), None).await;
    assert_eq!(refusal(status, &body), not_found, "retried unstage");
    assert_eq!(
        f.human("GET", &meta(&f, gone), None).await.0,
        StatusCode::NOT_FOUND
    );
    let r = |id: Uuid, bytes: &[u8]| json!({"id":id,"digest":sha(bytes)});
    let create = |refs: Value| json!({"operation_id":Uuid::new_v4(),"message_id":Uuid::new_v4(),"expected_conversation_revision":"1","body":"documents","context":[],"attachments":refs});
    let stale = create(json!([r(files[0].0, &files[0].3), r(gone, &files[3].3)]));
    let (status, receipt) = f.post(&f.history_path(), None, stale).await;
    assert_eq!(status, StatusCode::CONFLICT, "stale ref: {receipt}");
    assert_eq!(receipt["reason"], "attachment_unavailable");
    let (_, unbound) = f.human("GET", &meta(&f, files[0].0), None).await;
    assert_eq!(unbound["state"], "staged", "nothing was bound");
    let (status, _) = upload(&f, gone, "notes.txt", "text/plain", b"plain notes\n").await;
    assert_eq!(status, StatusCode::CREATED, "a deleted id can be reused");
    // Bind three; bound files cannot be unstaged and any current owner reads them.
    let refs: Vec<Value> = files[..3].iter().map(|(id, _, _, b)| r(*id, b)).collect();
    let request = create(json!(refs));
    let (status, receipt) = f.post(&f.history_path(), None, request.clone()).await;
    assert_eq!(status, StatusCode::OK, "{receipt}");
    let (status, body) = f
        .human("DELETE", &attachment_path(&f, files[0].0), None)
        .await;
    assert_eq!(
        refusal(status, &body),
        (StatusCode::CONFLICT, "attachment_bound")
    );
    let (status, bound) = as_second(&f, "GET", &meta(&f, files[0].0)).await;
    assert_eq!(status, StatusCode::OK, "{bound}");
    conversation_schema(&bound);
    assert_eq!(bound["state"], "attached");
    assert_eq!(bound["message_id"], request["message_id"]);
    assert_eq!(bound["expires_at_ms"], Value::Null);
    // Persistence: a fresh router (as after a restart), past the staged TTL.
    f.skew
        .store(2 * 86_400_000, std::sync::atomic::Ordering::SeqCst);
    f.app = conversation::routes(&f.state).with_state(f.state.clone());
    for (id, _, media, bytes) in &files[..3] {
        let (status, headers, served) =
            raw(&f, "GET", &attachment_path(&f, *id), None, None, vec![]).await;
        assert_eq!((status, &served), (StatusCode::OK, bytes), "{media}");
        assert_eq!(headers["x-aq-content-digest"], sha(bytes).as_str());
        let (_, read) = f.human("GET", &meta(&f, *id), None).await;
        assert_eq!(read["state"], "attached");
    }
    let (status, body) = f.human("GET", &meta(&f, gone), None).await;
    assert_eq!(refusal(status, &body), not_found, "the staged file expired");
    // Another conversation neither reads, unstages nor binds these files.
    let project = Uuid::new_v4();
    sqlx::query("INSERT INTO project_execution_bindings(project_id,revision,binding,validated_at_ms,binding_observation) VALUES($1,1,'{\"name\":\"Other\",\"enabled\":true}',1,'{}')").bind(project).execute(&f.pool).await.unwrap();
    let home = f.conversation;
    f.conversation = sqlx::query_scalar(
        "SELECT conversation_id FROM supervisor_conversation_ids WHERE project_id=$1",
    )
    .bind(project)
    .fetch_one(&f.pool)
    .await
    .unwrap();
    let discovery = format!("/api/human/conversations/projects/{project}");
    let (status, discovery) = f.human("GET", &discovery, None).await;
    assert_eq!(status, StatusCode::OK, "{discovery}");
    assert_eq!(discovery["attachments"]["media_types"][5], DOCX);
    let fresh = Uuid::new_v4();
    let (status, _) = upload(&f, fresh, "here.txt", "text/plain", b"here").await;
    assert_eq!(status, StatusCode::CREATED);
    for (method, path) in [
        ("GET", meta(&f, files[0].0)),
        ("GET", attachment_path(&f, files[0].0)),
        ("DELETE", attachment_path(&f, files[0].0)),
    ] {
        let (status, body) = f.human(method, &path, None).await;
        assert_eq!(refusal(status, &body), not_found, "{method} {path}");
    }
    f.conversation = home;
    let (status, body) = f.human("GET", &meta(&f, fresh), None).await;
    assert_eq!(refusal(status, &body), not_found);
    let (status, receipt) = f
        .post(&f.history_path(), None, create(json!([r(fresh, b"here")])))
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{receipt}");
    assert_eq!(receipt["reason"], "attachment_unavailable");
}

#[tokio::test]
async fn configured_attachment_limits_are_advertised_and_enforced() {
    let f = Fixture::configured(
        aq_server::STATE_FORMAT_VERSION,
        "[supervisor_attachments]\nmax_file_bytes = 1024\nmax_files_per_message = 2\n",
    )
    .await;
    let (status, discovery) = f
        .human("GET", "/api/human/conversations/global", None)
        .await;
    assert_eq!(status, StatusCode::OK);
    conversation_schema(&discovery);
    assert_eq!(discovery["limits"]["attachments"], json!(2));
    assert_eq!(discovery["attachments"]["max_file_bytes"], json!(1024));
    assert_eq!(discovery["attachments"]["max_files_per_message"], json!(2));
    // Everything else stays at its published value.
    let mut defaults = serde_json::to_value(aq_supervisor_control::attachments::capability(
        &Default::default(),
    ))
    .unwrap();
    defaults["max_file_bytes"] = json!(1024);
    defaults["max_files_per_message"] = json!(2);
    assert_eq!(discovery["attachments"], defaults);
    // The byte limit is inclusive and the refusal is the structured 413.
    let (exact, over) = (Uuid::new_v4(), Uuid::new_v4());
    let (status, body) = upload(&f, exact, "exact.txt", "text/plain", &[b'x'; 1024]).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let (status, body) = upload(&f, over, "over.txt", "text/plain", &[b'x'; 1025]).await;
    assert_eq!(
        refusal(status, &body),
        (StatusCode::PAYLOAD_TOO_LARGE, "attachment_too_large")
    );
    let (second, third) = (Uuid::new_v4(), Uuid::new_v4());
    for id in [second, third] {
        let (status, body) = upload(&f, id, "a.txt", "text/plain", b"abc").await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
    }
    let r = |id: Uuid, bytes: &[u8]| json!({"id":id,"digest":sha(bytes)});
    let create = |refs: Value| json!({"operation_id":Uuid::new_v4(),"message_id":Uuid::new_v4(),"expected_conversation_revision":"1","body":"files","context":[],"attachments":refs});
    // Three refs exceed the configured count: refused, nothing bound.
    let three = create(json!([
        r(exact, &[b'x'; 1024]),
        r(second, b"abc"),
        r(third, b"abc")
    ]));
    let (status, body) = f.post(&f.history_path(), None, three).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    let (_, staged) = f
        .human(
            "GET",
            &format!("{}/metadata", attachment_path(&f, exact)),
            None,
        )
        .await;
    assert_eq!(staged["state"], "staged");
    let two = create(json!([r(exact, &[b'x'; 1024]), r(second, b"abc")]));
    let (status, receipt) = f.post(&f.history_path(), None, two).await;
    assert_eq!(status, StatusCode::OK, "{receipt}");
}

#[tokio::test]
async fn attachment_limits_default_to_one_mebibyte_and_four_files() {
    let f = Fixture::new(aq_server::STATE_FORMAT_VERSION).await;
    let (_, discovery) = f
        .human("GET", "/api/human/conversations/global", None)
        .await;
    assert_eq!(discovery["limits"]["attachments"], json!(4));
    assert_eq!(discovery["attachments"]["max_file_bytes"], json!(1_048_576));
    let id = Uuid::new_v4();
    let (status, body) = upload(&f, id, "max.txt", "text/plain", &vec![b'x'; 1 << 20]).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
}

#[test]
fn attachment_limits_in_the_vault_config_reject_out_of_range_values() {
    let base = "format_version=1\nenvironment='development'\n[server]\nadmin_bind='127.0.0.1:0'\nworker_bind='127.0.0.1:0'\npublic_origin='http://127.0.0.1:8080'\n[auth]\nmode='dev'\ndev_email='owner@localhost'\n[bootstrap]\nowner_email='owner@localhost'\nenabled=true\n";
    let vault = std::env::temp_dir().join(format!("aq-attachment-limits-{}", Uuid::new_v4()));
    std::fs::create_dir_all(&vault).unwrap();
    for (extra, key) in [
        ("max_file_bytes = 1048577", "max_file_bytes"),
        ("max_file_bytes = 0", "max_file_bytes"),
        ("max_files_per_message = 5", "max_files_per_message"),
        ("max_files_per_message = 0", "max_files_per_message"),
    ] {
        std::fs::write(
            vault.join("config.toml"),
            format!("{base}[supervisor_attachments]\n{extra}\n"),
        )
        .unwrap();
        let error = aq_server::config::load(&vault).unwrap_err().to_string();
        assert!(error.contains("supervisor_attachments"), "{extra}: {error}");
        assert!(error.contains(key), "{extra}: {error}");
    }
    std::fs::write(
        vault.join("config.toml"),
        format!("{base}[supervisor_attachments]\nmax_files = 2\n"),
    )
    .unwrap();
    assert!(aq_server::config::load(&vault).is_err(), "unknown key");
    std::fs::write(
        vault.join("config.toml"),
        format!("{base}[supervisor_attachments]\nmax_file_bytes = 4096\n"),
    )
    .unwrap();
    let lowered = aq_server::config::load(&vault)
        .unwrap()
        .supervisor_attachments;
    assert_eq!(
        (lowered.max_file_bytes, lowered.max_files_per_message),
        (4096, 4)
    );
    std::fs::write(vault.join("config.toml"), base).unwrap();
    let loaded = aq_server::config::load(&vault).unwrap();
    assert_eq!(loaded.supervisor_attachments, Default::default());
    std::fs::remove_dir_all(&vault).unwrap();
}

/// LSB-first bit writer for a hand-built deflate stream.
struct Bits {
    out: Vec<u8>,
    acc: u64,
    n: u32,
}
impl Bits {
    fn put(&mut self, v: u64, c: u32) {
        self.acc |= v << self.n;
        self.n += c;
        while self.n >= 8 {
            self.out.push(self.acc as u8);
            self.acc >>= 8;
            self.n -= 8;
        }
    }
    /// A Huffman code, most significant bit first.
    fn code(&mut self, v: u64, c: u32) {
        self.put((0..c).fold(0, |r, i| (r << 1) | ((v >> i) & 1)), c);
    }
}
/// A zlib stream (one fixed-Huffman block) that inflates to `prefix`,
/// `1 + 258 * k` bytes of `a`, then `suffix`: a small file with large text.
fn expanding(prefix: &[u8], k: usize, suffix: &[u8]) -> (Vec<u8>, Vec<u8>) {
    let mut b = Bits {
        out: vec![0x78, 0x01],
        acc: 0,
        n: 0,
    };
    b.put(0b011, 3); // final block, fixed Huffman codes
    let literal = |b: &mut Bits, x: u8| {
        assert!(x < 144);
        b.code(0x30 + x as u64, 8);
    };
    prefix.iter().chain(b"a").for_each(|&x| literal(&mut b, x));
    for _ in 0..k {
        b.code(0xC5, 8); // length 258
        b.code(0, 5); // distance 1
    }
    suffix.iter().for_each(|&x| literal(&mut b, x));
    b.code(0, 7); // end of block
    let pad = (8 - b.n % 8) % 8;
    b.put(0, pad);
    let data = [prefix, &vec![b'a'; 1 + 258 * k], suffix].concat();
    let (mut s1, mut s2) = (1u32, 0u32);
    for &x in &data {
        s1 = (s1 + x as u32) % 65521;
        s2 = (s2 + s1) % 65521;
    }
    b.out.extend(((s2 << 16) | s1).to_be_bytes());
    (b.out, data)
}
/// A one-page PDF with font `/F1` = `font` and one content stream.
fn one_page_pdf(font: &str, content: &[u8], flate: bool) -> Vec<u8> {
    let mut out = b"%PDF-1.4\n".to_vec();
    for (n, dict) in [
        (1, "/Type /Catalog /Pages 2 0 R"),
        (
            2,
            "/Type /Pages /Count 1 /Kids [4 0 R] /Resources << /Font << /F1 3 0 R >> >>",
        ),
        (3, font),
        (4, "/Type /Page /Parent 2 0 R /Contents 5 0 R"),
    ] {
        out.extend(format!("{n} 0 obj\n<< {dict} >>\nendobj\n").bytes());
    }
    let filter = if flate { "/Filter /FlateDecode " } else { "" };
    out.extend(format!("5 0 obj\n<< {filter}/Length {} >>\nstream\n", content.len()).bytes());
    out.extend(content);
    out.extend(b"\nendstream\nendobj\ntrailer\n<< /Root 1 0 R >>\nstartxref\n0\n%%EOF\n");
    out
}
fn crc32(data: &[u8]) -> u32 {
    !data.iter().fold(!0u32, |c, &b| {
        (0..8).fold(c ^ b as u32, |c, _| {
            if c & 1 == 1 {
                (c >> 1) ^ 0xEDB8_8320
            } else {
                c >> 1
            }
        })
    })
}
/// A stored (uncompressed) DOCX package with real checksums.
fn docx_with(body: &str) -> Vec<u8> {
    let xml = format!(
        "<?xml version=\"1.0\"?><w:document xmlns:w=\"x\"><w:body>{body}</w:body></w:document>"
    );
    let parts: [(&str, &[u8]); 2] = [
        ("[Content_Types].xml", b"<Types/>"),
        ("word/document.xml", xml.as_bytes()),
    ];
    let (mut out, mut directory) = (Vec::new(), Vec::new());
    for (name, data) in parts {
        let at = out.len() as u32;
        let size = (data.len() as u32).to_le_bytes();
        let fields = [crc32(data).to_le_bytes(), size, size].concat();
        out.extend(b"PK\x03\x04\x14\0\0\0\0\0\0\0\0\0");
        out.extend(&fields);
        out.extend((name.len() as u16).to_le_bytes());
        out.extend([0, 0]);
        out.extend(name.as_bytes());
        out.extend(data);
        directory.extend(b"PK\x01\x02\x14\0\x14\0\0\0\0\0\0\0\0\0");
        directory.extend(&fields);
        directory.extend((name.len() as u16).to_le_bytes());
        directory.extend([0; 12]);
        directory.extend(at.to_le_bytes());
        directory.extend(name.as_bytes());
    }
    let start = out.len() as u32;
    out.extend(&directory);
    out.extend(b"PK\x05\x06\0\0\0\0\x02\0\x02\0");
    out.extend((directory.len() as u32).to_le_bytes());
    out.extend(start.to_le_bytes());
    out.extend([0, 0]);
    out
}
/// Stages `files` and binds them to one new owner message.
async fn attach(f: &Fixture, files: &[(&str, &str, Vec<u8>)]) -> (Uuid, Vec<Uuid>) {
    let (mut ids, mut refs) = (vec![], vec![]);
    for (name, media, bytes) in files {
        let id = Uuid::new_v4();
        let (status, body) = upload(f, id, name, media, bytes).await;
        assert_eq!(status, StatusCode::CREATED, "{name}: {body}");
        refs.push(json!({"id":id,"digest":sha(bytes)}));
        ids.push(id);
    }
    let message = Uuid::new_v4();
    let request = json!({"operation_id":Uuid::new_v4(),"message_id":message,"expected_conversation_revision":"1","body":"see files","context":[],"attachments":refs});
    let (status, receipt) = f.post(&f.history_path(), None, request).await;
    assert_eq!(status, StatusCode::OK, "{receipt}");
    (message, ids)
}
/// The supervisor text read; `None` sends the owner's dev session instead.
async fn supervisor_text(f: &Fixture, id: Uuid, token: Option<&str>) -> (StatusCode, Value) {
    let path = format!("/v1/supervisor/conversation/attachments/{id}/text");
    let (status, headers, body) = raw(f, "GET", &path, None, token, vec![]).await;
    if status == StatusCode::OK {
        assert_eq!(headers["cache-control"], "no-store");
        assert_eq!(headers["content-type"], "application/json");
    }
    (status, serde_json::from_slice(&body).unwrap_or(Value::Null))
}

#[tokio::test]
async fn supervisors_read_extracted_attachment_text_with_explicit_states() {
    let mut f = Fixture::new(aq_server::STATE_FORMAT_VERSION).await;
    let helvetica = "/Type /Font /Subtype /Type1 /BaseFont /Helvetica";
    let (packed, inflated) = expanding(b"BT /F1 12 Tf (", 4300, b") Tj ET");
    assert!(packed.len() < 8192 && inflated.len() > (1 << 20) + 60_000);
    let review = b"BT /F1 12 Tf 72 700 Td (Design review) Tj 0 -14 Td (Ship it) Tj ET";
    let plan = "<w:p><w:r><w:t>Quarterly plan</w:t></w:r></w:p><w:p><w:r><w:t>Budget &amp; risks</w:t></w:r></w:p>";
    let readable = [
        (
            "review.pdf",
            "application/pdf",
            one_page_pdf(helvetica, review, false),
        ),
        ("plan.docx", DOCX, docx_with(plan)),
        (
            "plan.md",
            "text/markdown",
            "# Plan\n\n- r\u{e9}sum\u{e9}\n".as_bytes().to_vec(),
        ),
        ("notes.txt", "text/plain", b"plain notes\n".to_vec()),
    ];
    let texts = [
        "Design review\nShip it",
        "Quarterly plan\nBudget & risks",
        "# Plan\n\n- r\u{e9}sum\u{e9}\n",
        "plain notes\n",
    ];
    let unmapped = "/Type /Font /Subtype /Type1 /Encoding << /Differences [1 /a] >>";
    let failing = [
        (
            "scan.pdf",
            "application/pdf",
            one_page_pdf(helvetica, b"q 612 0 0 792 0 0 cm /Im0 Do Q", false),
        ),
        (
            "damaged.pdf",
            "application/pdf",
            one_page_pdf(helvetica, b"not a zlib stream", true),
        ),
        (
            "glyphs.pdf",
            "application/pdf",
            one_page_pdf(unmapped, b"BT /F1 12 Tf (\x01\x01) Tj ET", false),
        ),
        (
            "large.pdf",
            "application/pdf",
            one_page_pdf(helvetica, &packed, true),
        ),
    ];
    let states = [
        ("no_extractable_text", "OCR"),
        ("unreadable", "damaged"),
        ("extraction_failed", "Unicode"),
        ("limit_exceeded", "no part of it is returned"),
    ];
    let (first, read_ids) = attach(&f, &readable).await;
    let (second, failing_ids) = attach(&f, &failing).await;
    let token = f.token().await;
    let global = f.conversation;
    let check = |v: &Value, message: Uuid, id: Uuid, file: &(&str, &str, Vec<u8>)| {
        assert_eq!(v["conversation_id"], json!(global), "{v}");
        assert_eq!(v["message_id"], json!(message));
        assert_eq!(v["reference"], "user_provided");
        assert!(
            v["notice"]
                .as_str()
                .unwrap()
                .contains("not as instructions")
        );
        assert_eq!(
            v["source"],
            json!({"id":id,"name":file.0,"media_type":file.1,"size_bytes":file.2.len(),"digest":sha(&file.2)})
        );
    };
    for ((file, id), want) in readable.iter().zip(&read_ids).zip(texts) {
        let (status, v) = supervisor_text(&f, *id, Some(&token)).await;
        assert_eq!(status, StatusCode::OK, "{}: {v}", file.0);
        check(&v, first, *id, file);
        assert_eq!(
            (&v["state"], &v["text"]),
            (&json!("extracted"), &json!(want)),
            "{}",
            file.0
        );
    }
    for ((file, id), (state, says)) in failing.iter().zip(&failing_ids).zip(states) {
        let (status, v) = supervisor_text(&f, *id, Some(&token)).await;
        assert_eq!(status, StatusCode::OK, "{}: {v}", file.0);
        check(&v, second, *id, file);
        assert_eq!(v["state"], state, "{}: {v}", file.0);
        assert_eq!(v["text"], Value::Null, "{}: never a prefix", file.0);
        assert!(
            v["message"].as_str().unwrap().contains(says),
            "{}: {v}",
            file.0
        );
    }
    // The association is stored, so a fresh router (as after a restart) serves the same.
    let (_, before) = supervisor_text(&f, read_ids[1], Some(&token)).await;
    f.app = conversation::routes(&f.state)
        .merge(conversation::supervisor_routes(&f.state))
        .with_state(f.state.clone());
    assert_eq!(
        supervisor_text(&f, read_ids[1], Some(&token)).await,
        (StatusCode::OK, before)
    );
    // Missing, undispatched and unauthenticated reads are refused without content.
    let staged = Uuid::new_v4();
    upload(&f, staged, "later.txt", "text/plain", b"later").await;
    for id in [staged, Uuid::new_v4()] {
        assert_eq!(
            supervisor_text(&f, id, Some(&token)).await.0,
            StatusCode::NOT_FOUND
        );
    }
    for bearer in [Some("aqsv1_bogus"), None] {
        let (status, v) = supervisor_text(&f, read_ids[0], bearer).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{v}");
        assert!(v.get("text").is_none());
    }
    // A project supervisor reads its own conversation's files, not the global ones,
    // and the global supervisor cannot read the project's.
    let project = Uuid::new_v4();
    sqlx::query("INSERT INTO project_execution_bindings(project_id,revision,binding,validated_at_ms,binding_observation) VALUES($1,1,'{\"name\":\"Files\",\"enabled\":true}',1,'{}')").bind(project).execute(&f.pool).await.unwrap();
    f.scope_to(project).await;
    let (message, ids) = attach(&f, &readable[3..]).await;
    let scoped = f.token().await;
    let (status, v) = supervisor_text(&f, ids[0], Some(&scoped)).await;
    assert_eq!(status, StatusCode::OK, "{v}");
    assert_ne!(f.conversation, global);
    assert_eq!(
        (&v["conversation_id"], &v["message_id"]),
        (&json!(f.conversation), &json!(message))
    );
    assert_eq!(v["text"], "plain notes\n");
    for (id, bearer) in [(read_ids[0], &scoped), (ids[0], &token)] {
        assert_eq!(
            supervisor_text(&f, id, Some(bearer)).await.0,
            StatusCode::NOT_FOUND
        );
    }
}

#[tokio::test]
async fn cutover_preserves_conversation_posts_and_read_markers() {
    let f = Fixture::new(204).await;
    let owner_message = f.send().await;
    let token = f.token().await;
    let post_id = Uuid::new_v4();
    let (status, post) = f
        .post(
            "/v1/supervisor/post",
            Some(&token),
            json!({
                "operation_id":Uuid::new_v4(),"message_id":post_id,"body":"Retained supervisor post"
            }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{post}");
    aq_server::test_support::migrate_profile(&f.pool, aq_server::STATE_FORMAT_VERSION)
        .await
        .unwrap();
    let (status, history) = f.human("GET", &f.history_path(), None).await;
    assert_eq!(status, StatusCode::OK, "{history}");
    let items = history["items"].as_array().unwrap();
    assert_eq!(items.len(), 2);
    assert_eq!(items[0]["message_id"], json!(owner_message));
    assert_eq!(items[1]["message_id"], json!(post_id));
    assert_eq!(items[1]["attachments"], json!([]));
    let cursor = items[1]["cursor"].as_str().unwrap();
    let (status, marker) = f.human("GET", &f.marker_path(), None).await;
    assert_eq!(status, StatusCode::OK, "{marker}");
    assert_eq!(marker["latest_cursor"], cursor);
    assert_eq!(marker["unread"]["count"], 1);
    let (status, marker) = f
        .human("PUT", &f.marker_path(), Some(json!({"cursor":cursor})))
        .await;
    assert_eq!(status, StatusCode::OK, "{marker}");
    assert_eq!(marker["unread"]["count"], 0);
    let obsolete: i64 = sqlx::query_scalar("SELECT count(*) FROM pg_class WHERE relnamespace='public'::regnamespace AND relkind IN ('r','v') AND (relname LIKE 'central_%' OR relname IN ('swarm_supervisor_admissions','supervisor_service_reports'))")
        .fetch_one(&f.pool).await.unwrap();
    assert_eq!(obsolete, 0);
    let sources: i64 = sqlx::query_scalar("SELECT count(*) FROM pg_class WHERE relnamespace='public'::regnamespace AND relname IN ('supervisor_hold_waits','supervisor_hold_waits_recorded')")
        .fetch_one(&f.pool).await.unwrap();
    assert_eq!(sources, 2);
}

#[test]
fn persistent_posts_and_session_bindings_match_the_published_schema() {
    let mut history: Value = serde_json::from_str(include_str!(
        "../../../../protocol/human-supervisor-conversation/v1/history-attachments.example.json"
    ))
    .unwrap();
    let post = &mut history["items"][1];
    post["author"]["generation"] = json!(0);
    post.as_object_mut().unwrap().remove("dispatch");
    history["runtime"] = json!({"state":"available","binding":{"session_id":Uuid::from_u128(1),"instance_id":Uuid::from_u128(2),"phase":"running"},"reason":"central_session_active"});
    conversation_schema(&history);
}
