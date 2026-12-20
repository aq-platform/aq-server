//! Real websocket frames and database authority; synchronization is by received
//! frames and completed handshakes, with no sleeps or elapsed-time assertions.
use super::{
    Fixture,
    global_tools::{project, session_token},
    inbox::inbox_mail,
};
use axum::{Router, http::StatusCode};
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio::net::{TcpListener, TcpStream};
use tokio_tungstenite::{
    MaybeTlsStream, WebSocketStream, connect_async,
    tungstenite::{Message, client::IntoClientRequest},
};
use uuid::Uuid;

type Socket = WebSocketStream<MaybeTlsStream<TcpStream>>;
struct Server(tokio::task::JoinHandle<()>);
impl Drop for Server {
    fn drop(&mut self) {
        self.0.abort();
    }
}
async fn serve(app: Router) -> (String, Server) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let task = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    (format!("ws://{addr}"), Server(task))
}
fn request(url: &str, token: Option<&str>) -> tokio_tungstenite::tungstenite::http::Request<()> {
    let mut request = url.into_client_request().unwrap();
    request
        .headers_mut()
        .insert("origin", "http://127.0.0.1:8080".parse().unwrap());
    if let Some(token) = token {
        request
            .headers_mut()
            .insert("authorization", format!("Bearer {token}").parse().unwrap());
    } else {
        request
            .headers_mut()
            .insert("x-aq-dev-email", "owner@localhost".parse().unwrap());
    }
    request
}
async fn message(socket: &mut Socket) -> Message {
    loop {
        match socket.next().await.unwrap().unwrap() {
            Message::Ping(bytes) => socket.send(Message::Pong(bytes)).await.unwrap(),
            Message::Pong(_) => (),
            message => return message,
        }
    }
}

#[tokio::test]
async fn frame_reaches_owner_and_other_supervisors_are_refused() {
    let mut f = Fixture::new(aq_server::STATE_FORMAT_VERSION).await;
    let token = session_token(&f, f.conversation).await;
    let target = project(&f, "Museum").await;
    let other = session_token(&f, target).await;
    sqlx::query("UPDATE supervisor_sessions SET heartbeat_at_ms=$1")
        .bind(i64::MAX)
        .execute(&f.pool)
        .await
        .unwrap();
    let admin = aq_server::build_admin_router(f.state.clone());
    f.app = admin.clone();
    #[cfg(feature = "supervisor_full_access")]
    let machine = aq_server::build_worker_router_with_owner_app(f.state.clone(), admin.clone());
    #[cfg(not(feature = "supervisor_full_access"))]
    let machine = aq_server::build_worker_router(f.state.clone());
    let (owner_url, _owner) = serve(admin).await;
    let (producer_url, _producer) = serve(machine.clone()).await;
    let path = format!("/v1/supervisor/{}/terminal-stream", f.conversation);
    assert!(
        connect_async(request(&format!("{producer_url}{path}"), Some(&other)))
            .await
            .is_err()
    );
    // Owner browser credentials are not producer credentials either.
    assert!(
        connect_async(request(&format!("{producer_url}{path}"), None))
            .await
            .is_err()
    );
    let (mut producer, _) = connect_async(request(&format!("{producer_url}{path}"), Some(&token)))
        .await
        .unwrap();
    let client = Uuid::new_v4();
    let (status, connected) = f
        .human(
            "POST",
            &format!("/api/supervisors/{}/terminal/connect", f.conversation),
            Some(json!({"client_id":client})),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{connected}");
    let generation = connected["generation"].as_u64().unwrap();
    let viewer_url = format!(
        "{owner_url}/api/supervisors/{}/terminal/live?client_id={client}&generation={generation}&read_only=true",
        f.conversation
    );
    assert!(
        connect_async(request(&viewer_url, Some(&other)))
            .await
            .is_err()
    );
    // Q7: even the owner cannot attach with input enabled.
    assert!(
        connect_async(request(
            &viewer_url.replace("read_only=true", "read_only=false"),
            None
        ))
        .await
        .is_err()
    );
    let mut wrong_origin = request(&viewer_url, None);
    wrong_origin
        .headers_mut()
        .insert("origin", "https://other.example".parse().unwrap());
    assert!(connect_async(wrong_origin).await.is_err());
    let (mut viewer, _) = connect_async(request(&viewer_url, None)).await.unwrap();
    let Message::Text(attach) = message(&mut producer).await else {
        panic!("attach expected")
    };
    let attach: Value = serde_json::from_str(&attach).unwrap();
    assert_eq!(attach["read_only"], true);
    let connection: Uuid = serde_json::from_value(attach["connection_id"].clone()).unwrap();
    producer
        .send(Message::Text(
            json!({"kind":"ready","connection_id":connection,"columns":80,"rows":24})
                .to_string()
                .into(),
        ))
        .await
        .unwrap();
    let Message::Text(ready) = message(&mut viewer).await else {
        panic!("ready expected")
    };
    assert_eq!(
        serde_json::from_str::<Value>(&ready).unwrap()["columns"],
        80
    );
    let bytes = b"\x1b[2JChecking museum merge queue";
    let frame = [connection.as_bytes().as_slice(), bytes].concat();
    producer.send(Message::Binary(frame.into())).await.unwrap();
    assert_eq!(
        message(&mut viewer).await,
        Message::Binary(bytes.to_vec().into())
    );
    // Binary input must disconnect the read-only viewer. The producer receives
    // only a detach, proving no input was sent to the controller.
    viewer
        .send(Message::Binary(b"x".to_vec().into()))
        .await
        .unwrap();
    let Message::Text(detach) = message(&mut producer).await else {
        panic!("detach expected")
    };
    assert_eq!(
        serde_json::from_str::<Value>(&detach).unwrap()["kind"],
        "detach"
    );
    #[cfg(feature = "supervisor_full_access")]
    {
        // The global owner bridge must not confer a terminal viewer identity.
        f.app = machine;
        let (status, _) = f
            .post(
                &format!(
                    "/v1/supervisor/owner/api/supervisors/{}/terminal/connect",
                    f.conversation
                ),
                Some(&token),
                json!({"client_id":Uuid::new_v4()}),
            )
            .await;
        assert_eq!(status, StatusCode::FORBIDDEN);
    }
}

#[tokio::test]
async fn list_matches_the_dashboard_contract() {
    let mut f = Fixture::new(aq_server::STATE_FORMAT_VERSION).await;
    session_token(&f, f.conversation).await;
    sqlx::query(
        "UPDATE supervisor_sessions SET heartbeat_at_ms=$2,restarts=2 WHERE conversation_id=$1",
    )
    .bind(f.conversation)
    .bind(i64::MAX)
    .execute(&f.pool)
    .await
    .unwrap();
    let received = inbox_mail(&f, f.conversation, "unread", 100).await;
    let read = inbox_mail(&f, f.conversation, "read", 101).await;
    sqlx::query("INSERT INTO supervisor_inbox_receipts(message_id,disposition,acknowledged_at_ms) VALUES($1,'read',102),($2,'received',102)").bind(read).bind(received).execute(&f.pool).await.unwrap();
    sqlx::query("INSERT INTO supervisor_digests(conversation_id,composed_at_ms,findings_digest,findings) VALUES($1,100,$2,'[{},{}]'),($1,101,$2,'[{}]')")
        .bind(f.conversation).bind(format!("sha256:{}","a".repeat(64))).execute(&f.pool).await.unwrap();
    let actor: Uuid =
        sqlx::query_scalar("SELECT actor_id FROM supervisor_controls WHERE conversation_id=$1")
            .bind(f.conversation)
            .fetch_one(&f.pool)
            .await
            .unwrap();
    for (at, command) in [(100i64, "task.list"), (101, "supervisor.inspect")] {
        sqlx::query("INSERT INTO command_audit(audit_id,recorded_at_ms,caller_kind,caller_id,command,decision,request_id) VALUES($1,$2,'supervisor',$3,$4,'allow',$5)")
            .bind(Uuid::new_v4()).bind(at).bind(actor).bind(command).bind(Uuid::new_v4()).execute(&f.pool).await.unwrap();
    }
    f.app = aq_server::build_admin_router(f.state.clone());
    let (status, list) = f.human("GET", "/api/supervisors", None).await;
    assert_eq!(status, StatusCode::OK, "{list}");
    let row = list["supervisors"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["id"] == f.conversation.to_string())
        .unwrap();
    let fixture: Value = serde_json::from_str(include_str!(
        "../../../../../protocol/supervisors/v1/list.example.json"
    ))
    .unwrap();
    let expected = &fixture["supervisors"][0];
    for key in [
        "phase",
        "running_since_ms",
        "restarts",
        "unread_count",
        "open_findings",
    ] {
        assert_eq!(row[key], expected[key], "{key}: {row}");
    }
    for key in ["command", "decision", "recorded_at_ms"] {
        assert_eq!(row["last_command"][key], expected["last_command"][key]);
    }
    assert_eq!(
        row["last_command"]["conversation_id"],
        f.conversation.to_string()
    );
    assert!(!row["session_id"].is_null());
    // Supervisors without a session expose stable empty values.
    let empty = project(&f, "Archive").await;
    let (_, list) = f.human("GET", "/api/supervisors", None).await;
    let row = list["supervisors"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["id"] == empty.to_string())
        .unwrap();
    for key in [
        "phase",
        "running_since_ms",
        "restarts",
        "unread_count",
        "open_findings",
        "last_command",
    ] {
        assert_eq!(row[key], fixture["supervisors"][1][key], "{key}");
    }
}

/// A controller whose steps fail keeps a fresh heartbeat (it is alive), so the
/// list must say it is degraded rather than running; recovery clears it.
#[tokio::test]
async fn a_failing_controller_with_a_fresh_heartbeat_lists_as_degraded_until_it_recovers() {
    let mut f = Fixture::new(aq_server::STATE_FORMAT_VERSION).await;
    session_token(&f, f.conversation).await;
    f.app = aq_server::build_admin_router(f.state.clone());
    let failing = "Controller degraded: settings stage failed (3 steps in a row since 2026-12-05T20:34:39Z); retrying";
    for (error, phase) in [(Some(failing), "degraded"), (None, "running")] {
        sqlx::query(
            "UPDATE supervisor_sessions SET heartbeat_at_ms=$2,last_error=$3 WHERE conversation_id=$1",
        )
        .bind(f.conversation)
        .bind(i64::MAX)
        .bind(error)
        .execute(&f.pool)
        .await
        .unwrap();
        let (status, list) = f.human("GET", "/api/supervisors", None).await;
        assert_eq!(status, StatusCode::OK, "{list}");
        let row = list["supervisors"]
            .as_array()
            .unwrap()
            .iter()
            .find(|r| r["id"] == f.conversation.to_string())
            .unwrap();
        assert_eq!(row["phase"], phase, "{row}");
        assert_eq!(row["last_error"], json!(error), "{row}");
    }
}

#[tokio::test]
async fn global_failure_notifies_once_until_recovery_and_disable_resolves() {
    use aq_server::notifications::{persistence::Service, policy::Policy};
    let f = Fixture::new(aq_server::STATE_FORMAT_VERSION).await;
    let project = Uuid::new_v4();
    let workspace = Uuid::new_v4();
    sqlx::query("INSERT INTO project_execution_bindings(project_id,revision,binding,validated_at_ms,binding_observation) VALUES($1,1,$2,1,'{}')")
        .bind(project).bind(json!({"enabled":true,"graph_workspace_id":workspace})).execute(&f.pool).await.unwrap();
    session_token(&f, f.conversation).await;
    let service = Service {
        pool: f.pool.clone(),
        configuration: None,
        public_origin: "https://aq.example".into(),
        clock: f.state.clock.clone(),
    };
    service.install(Uuid::new_v4()).await.unwrap();
    let policy = Policy::new(service);
    assert_eq!(policy.reconcile_global_supervisor().await.unwrap(), 0);
    // A dead controller (stale heartbeat) opens one attention episode.
    sqlx::query("UPDATE supervisor_sessions SET heartbeat_at_ms=0 WHERE conversation_id=$1")
        .bind(f.conversation)
        .execute(&f.pool)
        .await
        .unwrap();
    assert_eq!(policy.reconcile_global_supervisor().await.unwrap(), 1);
    assert_eq!(policy.reconcile_global_supervisor().await.unwrap(), 0);
    let summaries: Vec<String> =
        sqlx::query_scalar("SELECT definition->>'summary' FROM notification_messages")
            .fetch_all(&f.pool)
            .await
            .unwrap();
    assert_eq!(summaries.len(), 1);
    assert!(summaries[0].contains("Global supervisor unavailable"));
    // Recovery resolves the episode, and a later crashloop opens a new one.
    sqlx::query("UPDATE supervisor_sessions SET heartbeat_at_ms=1000000 WHERE conversation_id=$1")
        .bind(f.conversation)
        .execute(&f.pool)
        .await
        .unwrap();
    assert_eq!(policy.reconcile_global_supervisor().await.unwrap(), 1);
    sqlx::query("UPDATE supervisor_sessions SET phase='crashlooping' WHERE conversation_id=$1")
        .bind(f.conversation)
        .execute(&f.pool)
        .await
        .unwrap();
    assert_eq!(policy.reconcile_global_supervisor().await.unwrap(), 1);
    assert_eq!(policy.reconcile_global_supervisor().await.unwrap(), 0);
    sqlx::query("UPDATE supervisor_controls SET enabled=false WHERE conversation_id=$1")
        .bind(f.conversation)
        .execute(&f.pool)
        .await
        .unwrap();
    assert_eq!(policy.reconcile_global_supervisor().await.unwrap(), 1);
    assert_eq!(policy.reconcile_global_supervisor().await.unwrap(), 0);
    let (messages, open): (i64, i64) = sqlx::query_as("SELECT (SELECT count(*) FROM notification_messages),(SELECT count(*) FROM notification_episodes WHERE open)").fetch_one(&f.pool).await.unwrap();
    assert_eq!((messages, open), (2, 0));
}
