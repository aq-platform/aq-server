//! `global.git_admission_limits` and its hand-over to a stand-in aq-git.
use super::{Fixture, assert_refusal, set};
use aq_server::source_retention::{
    Runtime, SourceRetentionConfig,
    admission::{self, Pass},
};
use axum::http::StatusCode;
use serde_json::{Value, json};
use std::{
    path::Path,
    sync::{Arc, Mutex},
};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    sync::mpsc,
};

const UNIT: &str = "global.git_admission_limits";
const MUTATIONS: &str = "global.git_admission_limits.max_mutation_requests";

fn defaults() -> Value {
    json!({"max_child_waiters":64,"max_connections":64,"max_admitted_requests":64,"max_read_requests":32,
        "max_sync_requests":32,"max_mutation_requests":4,"max_heavy_operations":4})
}

/// What the stand-in holds: the limits `capabilities` reports (`Null` for an
/// aq-git from before `service.limits`) and the error code it answers
/// `service.limits` with, if any.
type Held = Arc<Mutex<(Value, Option<&'static str>)>>;

/// A stand-in aq-git on `socket`. Like aq-git, `service.limits` replaces the
/// limits it holds and `capabilities.limits.admission` reports them. Each
/// request it answered is passed on.
fn serve(socket: &Path, held: Held) -> mpsc::UnboundedReceiver<Value> {
    let listener = tokio::net::UnixListener::bind(socket).unwrap();
    let (seen, requests) = mpsc::unbounded_channel();
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let mut reader = BufReader::new(stream);
            let mut line = Vec::new();
            reader.read_until(b'\n', &mut line).await.unwrap();
            let request: Value = serde_json::from_slice(&line).unwrap();
            let mut reply =
                json!({"protocol_version":1,"request_id":request["request_id"],"ok":true});
            {
                let mut held = held.lock().unwrap();
                match (request["operation"].as_str().unwrap(), held.1) {
                    ("capabilities", _) if held.0.is_null() => {
                        reply["result"] = json!({"limits":{}})
                    }
                    ("capabilities", _) => reply["result"] = json!({"limits":{"admission":held.0}}),
                    ("service.limits", None) => {
                        held.0 = request["params"].clone();
                        reply["result"] = held.0.clone();
                    }
                    ("service.limits", Some(code)) => {
                        reply["ok"] = json!(false);
                        reply["error"] =
                            json!({"code":code,"message":"refused","details":{},"retry":"manual"});
                    }
                    (other, _) => panic!("unexpected operation {other}"),
                }
            }
            let mut bytes = serde_json::to_vec(&reply).unwrap();
            bytes.push(b'\n');
            reader.get_mut().write_all(&bytes).await.unwrap();
            let _ = seen.send(request);
        }
    });
    requests
}

/// A fixture whose aq-git socket is `dir/central.sock`.
async fn fixture(dir: &Path) -> Fixture {
    let mut f = Fixture::new().await;
    let runtime = Runtime::new(SourceRetentionConfig {
        keep_per_task: 2,
        max_age: 30 * 86400,
        git_socket: dir.join("central.sock"),
        git_root: dir.join("git"),
        staging_root: dir.join("stage"),
        bulk_concurrency: 1,
        incomplete_ttl_secs: 60,
        git_deadline_ms: 30_000,
    })
    .unwrap();
    f.state.source_retention = Some(Arc::new(runtime));
    f.admin = aq_server::build_admin_router(f.state.clone());
    f
}

/// The next `service.limits` request the stand-in answered.
async fn next_sent(requests: &mut mpsc::UnboundedReceiver<Value>) -> Value {
    loop {
        let request = requests.recv().await.unwrap();
        if request["operation"] == "service.limits" {
            return request;
        }
    }
}

async fn set_mutations(f: &Fixture, value: u64) {
    let revision = f.get(None, MUTATIONS).await["revision"].clone();
    let request = set(MUTATIONS, json!(value), &revision, "aq-git admission");
    let (status, saved) = f.command(None, "set", request).await;
    assert_eq!(status, StatusCode::OK, "{saved}");
}

#[tokio::test]
async fn the_setting_starts_at_aq_gits_defaults_and_takes_only_seven_counts() {
    let f = Fixture::new().await;
    let first = f.get(None, UNIT).await;
    assert_eq!(first["value"], defaults());
    assert_eq!(first["default"], defaults());
    // 0 switches a limit off.
    for value in [8, 0] {
        set_mutations(&f, value).await;
        assert_eq!(f.get(None, MUTATIONS).await["value"], value);
    }
    let revision = f.get(None, UNIT).await["revision"].clone();
    for invalid in [json!(-1), json!(1.5), json!("8"), Value::Null] {
        assert_refusal(
            f.command(None, "set", set(MUTATIONS, invalid, &revision, "Invalid"))
                .await,
            StatusCode::BAD_REQUEST,
            "invalid_setting",
        );
    }
    let (mut missing, mut unknown) = (defaults(), defaults());
    missing.as_object_mut().unwrap().remove("max_connections");
    unknown["max_children"] = json!(16);
    for invalid in [missing, unknown] {
        assert_refusal(
            f.command(None, "set", set(UNIT, invalid, &revision, "Invalid"))
                .await,
            StatusCode::BAD_REQUEST,
            "invalid_setting",
        );
    }
}

#[tokio::test]
async fn aq_git_gets_the_limits_at_start_on_a_change_and_again_after_it_restarts() {
    let dir = tempfile::tempdir().unwrap();
    let f = fixture(dir.path()).await;
    let held: Held = Arc::new(Mutex::new((defaults(), None)));
    let mut requests = serve(&dir.path().join("central.sock"), held.clone());

    // A Setting changed while the server was down reaches aq-git when it starts.
    set_mutations(&f, 8).await;
    let mut wanted = defaults();
    wanted["max_mutation_requests"] = json!(8);
    let (stop, stopped) = tokio::sync::watch::channel(false);
    let sender = tokio::spawn(admission::run(f.state.clone(), stopped));
    let sent = next_sent(&mut requests).await;
    // The whole set, and nothing that names a repository or an operation.
    assert_eq!(sent["params"], wanted);
    assert!(sent.get("repository_id").is_none() && sent.get("operation_id").is_none());

    // A change of the Setting is sent without waiting for the next timed pass.
    set_mutations(&f, 2).await;
    wanted["max_mutation_requests"] = json!(2);
    assert_eq!(next_sent(&mut requests).await["params"], wanted);
    stop.send(true).unwrap();
    sender.await.unwrap();

    // aq-git already reports the Setting: nothing is sent.
    assert_eq!(admission::reconcile(&f.state).await.unwrap(), Pass::InForce);
    // A restarted aq-git is back on its defaults and gets the Setting again.
    held.lock().unwrap().0 = defaults();
    assert_eq!(admission::reconcile(&f.state).await.unwrap(), Pass::Sent);
    assert_eq!(held.lock().unwrap().0, wanted);

    // An aq-git from before `service.limits` keeps its own limits; that is no error.
    *held.lock().unwrap() = (Value::Null, Some("unsupported_feature"));
    assert_eq!(
        admission::reconcile(&f.state).await.unwrap(),
        Pass::Unsupported
    );
    // A busy aq-git is an error, which the next pass tries again.
    *held.lock().unwrap() = (defaults(), Some("overloaded"));
    let error = admission::reconcile(&f.state).await.unwrap_err();
    assert!(error.to_string().contains("overloaded"), "{error}");
}
