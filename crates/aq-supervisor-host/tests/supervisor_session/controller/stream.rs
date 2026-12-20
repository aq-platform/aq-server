//! A real fixture CLI and tmux pane, transported by the controller's shared PTY.
use super::*;
use axum::{Router, extract::WebSocketUpgrade, routing::get};
use futures_util::StreamExt;

#[tokio::test]
async fn controller_streams_the_existing_pane_without_typing_or_starting_a_cli() {
    check_stream(Some(1)).await;
}

#[tokio::test]
async fn legacy_attach_receives_only_ready_and_pane_bytes() {
    check_stream(None).await;
}

async fn check_stream(protocol: Option<u64>) {
    let mut f = Fixture::new("claude").await;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    f.config.server_origin = format!("http://{}", listener.local_addr().unwrap());
    let (tx, mut frames) = tokio::sync::mpsc::channel(1);
    let app = Router::new().route("/v1/supervisor/{id}/terminal-stream", get(move |ws: WebSocketUpgrade| {
        let tx = tx.clone();
        async move { ws.on_upgrade(move |mut socket| async move {
            use axum::extract::ws::Message;
            let connection = Uuid::new_v4();
            let mut attach = json!({"kind":"attach","connection_id":connection,"generation":1,"read_only":true});
            if let Some(version) = protocol { attach["protocol"] = json!(version); }
            socket.send(Message::Text(attach.to_string().into())).await.unwrap();
            let mut text_frames = Vec::new();
            let mut bytes = Vec::new();
            while let Some(frame) = socket.next().await {
                match frame.unwrap() {
                    Message::Text(text) => {
                        // Stream v1: a ready, then the watch-start snapshot.
                        let frame: Value = serde_json::from_str(&text).unwrap();
                        assert!(frame["kind"] == "ready" || frame["kind"] == "snapshot", "{frame}");
                        assert_eq!(frame["version"].as_u64(), protocol);
                        text_frames.push(frame["kind"].as_str().unwrap().to_owned());
                        assert_eq!(frame["connection_id"], connection.to_string());
                    }
                    Message::Binary(frame) => {
                        assert_eq!(&frame[..16], connection.as_bytes());
                        bytes.extend_from_slice(&frame[16..]);
                        if bytes.windows(b"persistent-pane".len()).any(|b| b == b"persistent-pane") {
                            let expected = if protocol.is_some() { vec!["ready", "snapshot"] } else { vec!["ready"] };
                            assert_eq!(text_frames, expected);
                            tx.send(()).await.unwrap();
                            return;
                        }
                    }
                    Message::Ping(bytes) => socket.send(Message::Pong(bytes)).await.unwrap(),
                    _ => (),
                }
            }
        }) }
    }));
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let mut c = f.controller();
    c.step(1000).await.unwrap();
    f.wait_idle().await;
    f.input("PRINT persistent-pane").await;
    f.wait_input("PRINT persistent-pane").await;
    f.wait_idle().await;
    let pid = c.pane_pid().await.unwrap();
    c.step(1001).await.unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(30), frames.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(c.pane_pid().await.unwrap(), pid);
    let inputs = std::fs::read_to_string(f.home().join("inputs.log")).unwrap();
    assert_eq!(inputs.lines().count(), 2, "viewing types no input");
    f.stop(&mut c, 1002).await;
    server.abort();
    let _ = server.await;
}
