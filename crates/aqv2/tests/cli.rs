//! Boundary tests: real CLI translation and HTTP transport, pinned owner fixtures.
use aq_human_http::{Authentication, Client, Limits};
use axum::{
    Router,
    body::to_bytes,
    extract::{Request, State},
    http::StatusCode,
    response::IntoResponse,
    routing::any,
};
use serde_json::{Value, json};
use std::{
    collections::VecDeque,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::sync::mpsc;

#[path = "cli/host.rs"]
mod host;

#[path = "cli/channel.rs"]
mod channel;
#[path = "cli/result.rs"]
mod result;

struct Seen {
    method: String,
    path: String,
    headers: axum::http::HeaderMap,
    body: Value,
}
struct Server {
    origin: String,
    client: Client,
    seen: mpsc::UnboundedReceiver<Seen>,
    task: tokio::task::JoinHandle<()>,
}
impl Server {
    async fn next(&mut self) -> Seen {
        tokio::time::timeout(Duration::from_secs(1), self.seen.recv())
            .await
            .expect("CLI did not send expected request")
            .unwrap()
    }
}
impl Drop for Server {
    fn drop(&mut self) {
        self.task.abort();
    }
}
#[derive(Clone)]
struct Responses {
    values: Arc<Mutex<VecDeque<(StatusCode, Value)>>>,
    seen: mpsc::UnboundedSender<Seen>,
}
async fn handle(State(state): State<Responses>, request: Request) -> impl IntoResponse {
    let (parts, body) = request.into_parts();
    let bytes = to_bytes(body, 65537).await.unwrap();
    let body = if bytes.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&bytes).unwrap()
    };
    let request_id = body["operation_id"].clone();
    state
        .seen
        .send(Seen {
            method: parts.method.to_string(),
            path: parts.uri.to_string(),
            headers: parts.headers,
            body,
        })
        .unwrap();
    let mut response = state.values.lock().unwrap().pop_front().unwrap_or((
        StatusCode::INTERNAL_SERVER_ERROR,
        json!({"private":"must not leak"}),
    ));
    if response.1["data"]["operation_id"] == "echo-request-id" {
        response.1["data"]["operation_id"] = request_id;
    }
    (response.0, axum::Json(response.1))
}
async fn server(responses: Vec<(StatusCode, Value)>) -> Server {
    let (tx, rx) = mpsc::unbounded_channel();
    let app = Router::new().fallback(any(handle)).with_state(Responses {
        values: Arc::new(Mutex::new(responses.into())),
        seen: tx,
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let task = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    let client = Client::new(
        &origin,
        Authentication::LoopbackDevelopmentEmail("owner@example.test".into()),
        Limits::default(),
    )
    .unwrap();
    Server {
        origin,
        client,
        seen: rx,
        task,
    }
}
fn fixture(name: &str) -> Value {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../protocol/dashboard-actions/v1/fixtures")
        .join(name);
    serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap()
}
fn confirmed(id: &str) -> Value {
    let mut value = fixture("operation-confirmed.json");
    value["data"]["operation_id"] = json!(id);
    value
}

#[path = "cli/actions.rs"]
mod actions;
#[path = "cli/binary.rs"]
mod binary;
#[path = "cli/dependencies.rs"]
mod dependencies;
#[path = "cli/flags.rs"]
mod flags;
#[path = "cli/reads.rs"]
mod reads;
#[path = "cli/receipts.rs"]
mod receipts;

#[tokio::test]
async fn settings_cli_passes_markdown_revision_and_reason_and_keeps_refusal_details() {
    let key = "global.intelligence.profiles.standard-high";
    let markdown = "---\nid: standard-high\n---\n";
    let mut srv = server(vec![
        (StatusCode::OK, json!({"value":markdown,"revision":"7"})),
        (StatusCode::CONFLICT, json!({
            "code":"stale_revision","command":"settings.set","message":"Read the current revision",
            "effect":"not_applied","key":key,"unit":key,"current_revision":"8",
        })),
    ]).await;
    let read = aqv2::execute(srv.client.clone(), &["settings", "get", key])
        .await
        .unwrap();
    assert_eq!(read["revision"], "7");
    let seen = srv.next().await;
    assert_eq!(seen.path, "/api/v1/commands/settings.get");
    assert_eq!(seen.body, json!({"params":{"key":key}}));

    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("level.md");
    std::fs::write(&file, markdown).unwrap();
    let operation = uuid::Uuid::new_v4().to_string();
    let args = [
        "settings",
        "set",
        key,
        "--expected-revision",
        "7",
        "--value-file",
        file.to_str().unwrap(),
        "--operation-id",
        &operation,
        "--reason",
        "New model",
    ];
    let refused = aqv2::execute(srv.client.clone(), &args).await.unwrap_err();
    assert_eq!(aqv2::exit_code(&refused), 11);
    assert_eq!(refused["current_revision"], "8");
    assert_eq!(refused["operation_id"], operation);
    let seen = srv.next().await;
    assert_eq!(seen.path, "/api/v1/commands/settings.set");
    assert_eq!(
        seen.body,
        json!({
            "operation_id":operation,"reason":"New model",
            "params":{"key":key,"value":markdown,"expected_revision":"7"}
        })
    );
}

#[tokio::test]
async fn provider_login_import_uploads_local_file_and_returns_only_metadata() {
    let login = json!({"auth_method": "consumer", "id_token_email": "owner@example.com",
        "token": {"access_token": "access", "refresh_token": "refresh", "token_type": "Bearer",
            "expiry": "2026-12-12T12:00:00Z", "expires_in": 3600}})
    .to_string();
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("login");
    std::fs::write(&file, &login).unwrap();
    let mut srv = server(vec![(
        StatusCode::OK,
        json!({"provider": "google", "version": 2}),
    )])
    .await;
    let op = uuid::Uuid::new_v4().to_string();
    let value = aqv2::execute(
        srv.client.clone(),
        &[
            "provider",
            "login",
            "import",
            "google",
            "--file",
            file.to_str().unwrap(),
            "--operation-id",
            &op,
        ],
    )
    .await
    .unwrap();
    assert_eq!(value, json!({"provider": "google", "version": 2}));
    let sent = srv.next().await;
    assert_eq!(sent.path, "/api/v1/commands/provider.login.import");
    assert_eq!(sent.body["params"]["login"], login);
    assert_eq!(sent.body["params"]["operation_id"], op);
    assert_eq!(sent.body["operation_id"], op);
    let link = dir.path().join("link");
    std::os::unix::fs::symlink(&file, &link).unwrap();
    assert!(
        aqv2::execute(
            srv.client.clone(),
            &[
                "provider",
                "login",
                "import",
                "google",
                "--file",
                link.to_str().unwrap()
            ]
        )
        .await
        .is_err()
    );
}
